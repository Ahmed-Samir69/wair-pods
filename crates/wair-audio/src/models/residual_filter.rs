//! Residual spectral post-filter (`Modes/ResidualFilterStage.cs`).

use crate::dsp::stft::Stft;
use crate::stage::{FRAME, MicStage};

const FFT_SIZE: usize = 960;
const HOP: usize = FRAME;
const POWER_SMOOTHING: f32 = 0.8;
/// 10^(5 dB/s * 0.01 s / 10)
const NOISE_RISE_PER_HOP: f32 = 1.0116;
const POWER_FLOOR: f32 = 1e-12;
/// About -120 dBFS.
const SILENCE_LEVEL: f32 = 1e-6;
const OVERSUBTRACTION: f32 = 2.0;
const GAIN_SMOOTHING: f32 = 0.7;
/// -20 dB.
const FLOOR: f32 = 0.1;

/// Residual spectral post-filter (Wiener-type) for noise a model lets through while speech is present (between
/// pitch harmonics, coarse high bands). Wraps the model stage: the noise power is tracked on the NOISY input (the
/// model output is near silent between words, so it carries no usable noise estimate), the per-bin gain
/// G = max(1 - a N / |Y|^2, floor) is computed from the noisy input delayed by the model latency, smoothed over time
/// and applied to the model output. Without a model it is a plain Wiener-type suppressor on its own input.
/// STFT 960 / 480 sqrt-Hann (50 Hz bins), adds 480 samples (10 ms) to the model latency.
/// Noise tracking: power smoothed over about 45 ms (0.8 per hop), continuous minimum that rises at most 5 dB/s.
/// One caller at a time, no allocation per frame.
pub struct ResidualFilterStage {
    model: Option<Box<dyn MicStage>>,
    model_latency: usize,
    output: Stft,
    reference: Stft,
    delay: Vec<f32>,
    output_spectrum: Vec<f32>,
    reference_spectrum: Vec<f32>,
    power: Vec<f32>,
    noise: Vec<f32>,
    gain: Vec<f32>,
    started: bool,
}

impl ResidualFilterStage {
    /// `model`: stage to post-filter (owned); `None` = filter the input itself. `model_latency_samples`:
    /// input-to-output delay of `model` in samples.
    pub fn new(model: Option<Box<dyn MicStage>>, model_latency_samples: usize) -> Self {
        let output = Stft::new(FFT_SIZE, HOP);
        let bins = output.bins();
        Self {
            model,
            model_latency: model_latency_samples,
            output,
            reference: Stft::new(FFT_SIZE, HOP),
            delay: vec![0.0; model_latency_samples + HOP],
            output_spectrum: vec![0.0; 2 * bins],
            reference_spectrum: vec![0.0; 2 * bins],
            power: vec![0.0; bins],
            noise: vec![0.0; bins],
            gain: vec![1.0; bins],
            started: false,
        }
    }

    fn update_gains(&mut self) {
        for k in 0..self.gain.len() {
            let (re, im) = (self.reference_spectrum[2 * k], self.reference_spectrum[2 * k + 1]);
            let p = re * re + im * im + POWER_FLOOR;
            let power = if self.started { POWER_SMOOTHING * self.power[k] + (1.0 - POWER_SMOOTHING) * p } else { p };
            self.power[k] = power;
            self.noise[k] = if self.started { power.min(self.noise[k] * NOISE_RISE_PER_HOP) } else { power };
            let gain = (1.0 - OVERSUBTRACTION * self.noise[k] / p).max(FLOOR);
            self.gain[k] = GAIN_SMOOTHING * self.gain[k] + (1.0 - GAIN_SMOOTHING) * gain;
        }
        self.started = true;
    }
}

impl MicStage for ResidualFilterStage {
    fn process(&mut self, frame: &mut [f32]) {
        let track;
        if let Some(model) = &mut self.model {
            // Delay line: after the shift, delay[..HOP] is the input from model_latency samples ago.
            self.delay.copy_within(HOP..HOP + self.model_latency, 0);
            self.delay[self.model_latency..].copy_from_slice(frame);
            let reference = &self.delay[..HOP];
            track = is_signal(reference);
            self.reference.analyze(reference, &mut self.reference_spectrum);
            model.process(frame);
            self.output.analyze(frame, &mut self.output_spectrum);
        } else {
            track = is_signal(frame);
            self.output.analyze(frame, &mut self.output_spectrum);
            self.reference_spectrum.copy_from_slice(&self.output_spectrum);
        }
        // Digital silence (stream start, delay line still empty) would pin the minimum tracker at zero: such frames
        // keep the previous estimate and gains.
        if track {
            self.update_gains();
        }
        for (k, &g) in self.gain.iter().enumerate() {
            self.output_spectrum[2 * k] *= g;
            self.output_spectrum[2 * k + 1] *= g;
        }
        self.output.synthesize(&self.output_spectrum, frame);
    }
}

fn is_signal(samples: &[f32]) -> bool {
    samples.iter().any(|x| x.abs() > SILENCE_LEVEL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                0.05 * ((state as f32 / u32::MAX as f32) * 2.0 - 1.0)
            })
            .collect()
    }

    fn energy(x: &[f32]) -> f64 {
        x.iter().map(|&v| v as f64 * v as f64).sum()
    }

    #[test]
    fn stationary_noise_is_attenuated_on_its_own() {
        let mut stage = ResidualFilterStage::new(None, 0);
        let x = noise(FRAME * 300, 99);
        let mut y = Vec::new();
        for chunk in x.chunks(FRAME) {
            let mut frame = [0.0; FRAME];
            frame.copy_from_slice(chunk);
            stage.process(&mut frame);
            y.extend_from_slice(&frame);
        }
        let tail = FRAME * 100;
        let ratio = energy(&y[tail..]) / energy(&x[tail..]);
        assert!(ratio < 0.1, "noise energy ratio {ratio}");
        assert!(y.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn digital_silence_stays_silent_and_finite() {
        let mut stage = ResidualFilterStage::new(None, 0);
        let mut frame = [0.0; FRAME];
        for _ in 0..10 {
            stage.process(&mut frame);
            assert!(frame.iter().all(|&v| v == 0.0));
        }
    }

    struct Delay(Vec<f32>);
    impl MicStage for Delay {
        fn process(&mut self, frame: &mut [f32]) {
            let n = self.0.len() - FRAME;
            self.0[n..].copy_from_slice(frame);
            frame.copy_from_slice(&self.0[..FRAME]);
            self.0.copy_within(FRAME.., 0);
        }
    }

    #[test]
    fn a_wrapped_model_runs_and_its_output_is_filtered() {
        let latency = 960;
        let mut stage = ResidualFilterStage::new(Some(Box::new(Delay(vec![0.0; latency + FRAME]))), latency);
        let x = noise(FRAME * 300, 7);
        let mut y = Vec::new();
        for chunk in x.chunks(FRAME) {
            let mut frame = [0.0; FRAME];
            frame.copy_from_slice(chunk);
            stage.process(&mut frame);
            y.extend_from_slice(&frame);
        }
        let tail = FRAME * 100;
        let ratio = energy(&y[tail..]) / energy(&x[tail..]);
        assert!(ratio < 0.1, "noise energy ratio {ratio}");
    }
}
