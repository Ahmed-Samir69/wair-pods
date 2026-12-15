//! 16 kHz model on the low band of the 48 kHz stream (`Onnx/BandSplit16k.cs`).

use crate::dsp::resampler::{Downsampler48To16, FACTOR, Upsampler16To48};
use crate::stage::FRAME;

/// What a 16 kHz model stage does with the 8-24 kHz band it cannot see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HighBand {
    /// Scaled by the model's own gain in the 4-8 kHz band (enhanced / noisy energy, per 10 ms frame).
    GainTransfer,
    /// Passed through unchanged (delayed to stay aligned).
    Pass,
}

/// 16 kHz samples per 10 ms frame.
pub const BLOCK: usize = FRAME / FACTOR;

const ROUND_TRIP: usize = Downsampler48To16::LATENCY_SAMPLES * FACTOR + Upsampler16To48::LATENCY_SAMPLES;
const BAND_FLOOR: f32 = 1e-10;

/// Runs a 16 kHz model on the low band of the 48 kHz stream. [`split`](Self::split) turns a 480-sample frame into
/// 160 samples at 16 kHz and keeps the rest (input minus the 16 kHz round trip, so low + high = input exactly); the
/// model processes those 160 samples with a fixed delay of `model_latency` samples; [`merge`](Self::merge)
/// upsamples the result and adds the high band, delayed to match and handled per [`HighBand`]. Total delay =
/// 270 + 3 x model_latency at 48 kHz. No allocation per call; one caller at a time.
pub struct BandSplit16k {
    mode: HighBand,
    down: Downsampler48To16,
    up_enhanced: Upsampler16To48,
    up_noisy: Upsampler16To48,
    noisy_band: HighPass,
    enhanced_band: HighPass,
    input_delay: Vec<f32>,
    high_delay: Vec<f32>,
    noisy_delay: Vec<f32>,
    high: [f32; FRAME],
    low_up: [f32; FRAME],
    scratch: [f32; BLOCK],
    gain: f32,
    noisy_energy: f32,
}

impl BandSplit16k {
    /// `model_latency`: delay of the 16 kHz model path in 16 kHz samples (including its own buffering).
    pub fn new(model_latency: usize, mode: HighBand) -> Self {
        Self {
            mode,
            down: Downsampler48To16::new(),
            up_enhanced: Upsampler16To48::new(),
            up_noisy: Upsampler16To48::new(),
            noisy_band: HighPass::new(16000.0, 4000.0, 0.707),
            enhanced_band: HighPass::new(16000.0, 4000.0, 0.707),
            input_delay: vec![0.0; ROUND_TRIP + FRAME],
            high_delay: vec![0.0; FACTOR * model_latency + FRAME],
            noisy_delay: vec![0.0; model_latency + BLOCK],
            high: [0.0; FRAME],
            low_up: [0.0; FRAME],
            scratch: [0.0; BLOCK],
            gain: 1.0,
            noisy_energy: 0.0,
        }
    }

    /// Takes a 480-sample 48 kHz frame, writes its 160-sample 16 kHz low band for the model.
    pub fn split(&mut self, frame48k: &[f32], low16k: &mut [f32]) {
        self.down.process(frame48k, low16k);
        // High band = input delayed by the round trip minus the round trip itself.
        self.up_noisy.process(low16k, &mut self.low_up);
        delay(&mut self.input_delay, frame48k, &mut self.high);
        for (h, l) in self.high.iter_mut().zip(&self.low_up) {
            *h -= l;
        }
        delay_in_place(&mut self.high_delay, &mut self.high);
        if self.mode == HighBand::GainTransfer {
            // Noisy 4-8 kHz energy of the block the model returns now (model_latency samples ago).
            delay(&mut self.noisy_delay, low16k, &mut self.scratch);
            self.noisy_band.process(&mut self.scratch);
            self.noisy_energy = sum_squares(&self.scratch);
        }
    }

    /// Takes the model's 160-sample output (the low band, delayed by model_latency) and writes the 48 kHz frame.
    pub fn merge(&mut self, enhanced16k: &[f32], frame48k: &mut [f32]) {
        self.up_enhanced.process(enhanced16k, frame48k);
        let mut target = 1.0f32;
        if self.mode == HighBand::GainTransfer {
            self.scratch.copy_from_slice(enhanced16k);
            self.enhanced_band.process(&mut self.scratch);
            let enhanced = sum_squares(&self.scratch);
            target = 1f32.min(((enhanced + BAND_FLOOR) / (self.noisy_energy + BAND_FLOOR)).sqrt());
        }
        // Linear gain ramp across the frame avoids steps between frames.
        let step = (target - self.gain) / FRAME as f32;
        for (out, &h) in frame48k.iter_mut().zip(&self.high) {
            self.gain += step;
            *out += self.gain * h;
        }
        self.gain = target;
    }
}

fn sum_squares(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

/// Delay line: `line` holds (delay + block) samples.
fn delay(line: &mut [f32], input: &[f32], output: &mut [f32]) {
    output.copy_from_slice(input);
    delay_in_place(line, output);
}

/// Delay line on a buffer in place: `line` holds (delay + block) samples.
fn delay_in_place(line: &mut [f32], block: &mut [f32]) {
    let n = block.len();
    let delay = line.len() - n;
    line[delay..].copy_from_slice(block);
    block.copy_from_slice(&line[..n]);
    line.copy_within(n..n + delay, 0);
}

/// RBJ cookbook high-pass, transposed direct form II (as `Dsp/Biquad.cs`).
struct HighPass {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl HighPass {
    fn new(sample_rate: f32, frequency: f32, q: f32) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * frequency as f64 / sample_rate as f64;
        let (cos, alpha) = (w0.cos(), w0.sin() / (2.0 * q as f64));
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos) / 2.0 / a0) as f32,
            b1: (-(1.0 + cos) / a0) as f32,
            b2: ((1.0 + cos) / 2.0 / a0) as f32,
            a1: (-2.0 * cos / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn process(&mut self, samples: &mut [f32]) {
        let (mut z1, mut z2) = (self.z1, self.z2);
        for s in samples.iter_mut() {
            let x = *s;
            let y = self.b0 * x + z1;
            z1 = self.b1 * x - self.a1 * y + z2;
            z2 = self.b2 * x - self.a2 * y;
            *s = y;
        }
        // Flush denormals once per block (digital silence after a gate would otherwise decay into them).
        self.z1 = if z1.abs() < 1e-25 { 0.0 } else { z1 };
        self.z2 = if z2.abs() < 1e-25 { 0.0 } else { z2 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize) -> Vec<f32> {
        let mut state = 0x1234_5678u32;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32) - 0.5
            })
            .collect()
    }

    /// With an identity "model" of latency L, the output is the input delayed by 270 + 3 L.
    fn identity(mode: HighBand) {
        let latency = 37;
        let mut split = BandSplit16k::new(latency, mode);
        let mut model_delay = vec![0.0; latency + BLOCK];
        let x = noise(FRAME * 40);
        let mut low = [0.0; BLOCK];
        let mut frame = [0.0; FRAME];
        let mut y = Vec::new();
        for chunk in x.chunks(FRAME) {
            split.split(chunk, &mut low);
            delay_in_place(&mut model_delay, &mut low);
            split.merge(&low, &mut frame);
            y.extend_from_slice(&frame);
        }
        let total = ROUND_TRIP + FACTOR * latency;
        for n in total..y.len() {
            assert!((y[n] - x[n - total]).abs() < 1e-4, "{mode:?} sample {n}: {} vs {}", y[n], x[n - total]);
        }
    }

    #[test]
    fn an_identity_model_gives_back_the_delayed_input() {
        identity(HighBand::Pass);
        identity(HighBand::GainTransfer);
    }

    #[test]
    fn a_silencing_model_also_silences_the_high_band_with_gain_transfer() {
        let mut split = BandSplit16k::new(0, HighBand::GainTransfer);
        let x = noise(FRAME * 20);
        let mut low = [0.0; BLOCK];
        let mut frame = [0.0; FRAME];
        let mut last = 0.0;
        for chunk in x.chunks(FRAME) {
            split.split(chunk, &mut low);
            low.fill(0.0);
            split.merge(&low, &mut frame);
            last = sum_squares(&frame);
        }
        assert!(last < 1e-6, "energy {last}");
    }

    #[test]
    fn the_high_pass_blocks_dc_and_passes_nyquist() {
        let mut hp = HighPass::new(16000.0, 4000.0, 0.707);
        let mut dc = [1.0f32; 400];
        hp.process(&mut dc);
        assert!(dc[399].abs() < 1e-4);
        let mut hp = HighPass::new(16000.0, 4000.0, 0.707);
        let mut nyquist: Vec<f32> = (0..400).map(|n| if n % 2 == 0 { 1.0 } else { -1.0 }).collect();
        hp.process(&mut nyquist);
        assert!((nyquist[399].abs() - 1.0).abs() < 1e-3);
    }
}
