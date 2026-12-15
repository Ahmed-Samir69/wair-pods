//! 48 kHz <-> 16 kHz resampling (`Dsp/Resampler.cs`).
//!
//! Linear-phase low-pass shared by [`Downsampler48To16`] and [`Upsampler16To48`]: Kaiser-windowed sinc at 48 kHz,
//! 6 * 45 + 1 = 271 taps (delay 135 samples at 48 kHz = 45 at 16 kHz), cutoff 7.5 kHz, Kaiser beta 8.96 (about
//! 90 dB stopband): passband to about 7 kHz, stopband from about 8 kHz.

use std::sync::OnceLock;

pub const FACTOR: usize = 3;
pub const HALF_ORDER_16K: usize = 45;
pub const TAPS: usize = 6 * HALF_ORDER_16K + 1;
pub const MAX_INPUT_48K: usize = 480;

const CUTOFF_HZ: f64 = 7500.0;
const SAMPLE_RATE: f64 = 48000.0;
const KAISER_BETA: f64 = 8.96;

/// Filter taps with DC gain 1 (symmetric, so also its own reverse).
pub fn filter() -> &'static [f32; TAPS] {
    static FILTER: OnceLock<[f32; TAPS]> = OnceLock::new();
    FILTER.get_or_init(design)
}

/// Dot product of two equal-length slices (eight lanes, so the compiler can vectorize it).
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut acc = [0.0f32; 8];
    let (ca, ra) = a.as_chunks::<8>();
    let (cb, rb) = b.as_chunks::<8>();
    for (x, y) in ca.iter().zip(cb) {
        for l in 0..8 {
            acc[l] += x[l] * y[l];
        }
    }
    let mut sum = acc.iter().sum::<f32>();
    for (x, y) in ra.iter().zip(rb) {
        sum += x * y;
    }
    sum
}

fn design() -> [f32; TAPS] {
    let center = TAPS / 2;
    let fc = CUTOFF_HZ / SAMPLE_RATE;
    let i0_beta = bessel_i0(KAISER_BETA);
    let mut taps = [0.0f64; TAPS];
    let mut total = 0.0;
    for (n, tap) in taps.iter_mut().enumerate() {
        let t = n as f64 - center as f64;
        let sinc = if t == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * t).sin() / (std::f64::consts::PI * t) };
        let r = t / center as f64;
        *tap = sinc * bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / i0_beta;
        total += *tap;
    }
    taps.map(|t| (t / total) as f32)
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..50 {
        let f = x / (2 * k) as f64;
        term *= f * f;
        sum += term;
    }
    sum
}

/// Streaming 48 kHz to 16 kHz decimator (mono float): filter with [`filter`], keep every third sample. Input
/// length a multiple of 3 up to 480 (one 10 ms frame), output one third of it. Delay
/// [`LATENCY_SAMPLES`](Self::LATENCY_SAMPLES) = 45 samples at 16 kHz (2.8125 ms). No allocation per call; one caller
/// at a time.
pub struct Downsampler48To16 {
    buffer: [f32; Self::HISTORY + MAX_INPUT_48K],
}

impl Default for Downsampler48To16 {
    fn default() -> Self {
        Self::new()
    }
}

impl Downsampler48To16 {
    /// Output delay in 16 kHz samples.
    pub const LATENCY_SAMPLES: usize = HALF_ORDER_16K;

    const HISTORY: usize = TAPS - 1;

    pub fn new() -> Self {
        Self { buffer: [0.0; Self::HISTORY + MAX_INPUT_48K] }
    }

    pub fn process(&mut self, input48k: &[f32], output16k: &mut [f32]) {
        let count = input48k.len();
        assert!(
            count <= MAX_INPUT_48K && count == output16k.len() * FACTOR,
            "input must be 3 x output samples, at most 480"
        );
        self.buffer[Self::HISTORY..Self::HISTORY + count].copy_from_slice(input48k);
        let filter = filter();
        for (i, out) in output16k.iter_mut().enumerate() {
            *out = dot(filter, &self.buffer[FACTOR * i..FACTOR * i + TAPS]);
        }
        self.buffer.copy_within(count..count + Self::HISTORY, 0);
    }
}

const PHASE_TAPS: usize = TAPS.div_ceil(FACTOR);

/// Streaming 16 kHz to 48 kHz interpolator (mono float): polyphase form of zero-stuffing by 3 and filtering with
/// [`filter`] (gain 3). Input length up to 160 (one 10 ms frame), output three times it. Delay
/// [`LATENCY_SAMPLES`](Self::LATENCY_SAMPLES) = 135 samples at 48 kHz (2.8125 ms). No allocation per call; one
/// caller at a time.
pub struct Upsampler16To48 {
    buffer: [f32; Self::HISTORY + Self::MAX_INPUT],
}

impl Default for Upsampler16To48 {
    fn default() -> Self {
        Self::new()
    }
}

impl Upsampler16To48 {
    /// Output delay in 48 kHz samples.
    pub const LATENCY_SAMPLES: usize = HALF_ORDER_16K * FACTOR;

    const HISTORY: usize = PHASE_TAPS - 1;
    const MAX_INPUT: usize = MAX_INPUT_48K / FACTOR;

    pub fn new() -> Self {
        Self { buffer: [0.0; Self::HISTORY + Self::MAX_INPUT] }
    }

    pub fn process(&mut self, input16k: &[f32], output48k: &mut [f32]) {
        let count = input16k.len();
        assert!(
            count <= Self::MAX_INPUT && output48k.len() == count * FACTOR,
            "output must be 3 x input samples, input at most 160"
        );
        self.buffer[Self::HISTORY..Self::HISTORY + count].copy_from_slice(input16k);
        let phases = phases();
        for n in 0..count {
            let window = &self.buffer[n..n + PHASE_TAPS];
            for (r, phase) in phases.iter().enumerate() {
                output48k[FACTOR * n + r] = dot(phase, window);
            }
        }
        self.buffer.copy_within(count..count + Self::HISTORY, 0);
    }
}

/// y\[3n + r\] = 3 sum_k h\[3k + r\] x\[n - k\]; stored reversed (oldest input first) so each output is one dot
/// product with the history window ending at x\[n\].
fn phases() -> &'static [[f32; PHASE_TAPS]; FACTOR] {
    static PHASES: OnceLock<[[f32; PHASE_TAPS]; FACTOR]> = OnceLock::new();
    PHASES.get_or_init(|| {
        let filter = filter();
        let mut phases = [[0.0; PHASE_TAPS]; FACTOR];
        for (r, phase) in phases.iter_mut().enumerate() {
            for k in 0..PHASE_TAPS {
                let tap = FACTOR * k + r;
                phase[PHASE_TAPS - 1 - k] = if tap < TAPS { FACTOR as f32 * filter[tap] } else { 0.0 };
            }
        }
        phases
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn sine(freq: f64, rate: f64, n: usize, offset: usize) -> Vec<f32> {
        (0..n).map(|t| (0.5 * (2.0 * PI * freq * (t + offset) as f64 / rate).sin()) as f32).collect()
    }

    /// Frequency of a sine by least squares over candidate frequencies (Goertzel peak).
    fn peak_frequency(x: &[f32], rate: f64) -> f64 {
        let power = |f: f64| {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (t, &v) in x.iter().enumerate() {
                let a = 2.0 * PI * f * t as f64 / rate;
                re += v as f64 * a.cos();
                im -= v as f64 * a.sin();
            }
            re * re + im * im
        };
        let mut best = (0.0, 0.0);
        let mut f = 100.0;
        while f < rate / 2.0 {
            let p = power(f);
            if p > best.1 {
                best = (f, p);
            }
            f += 10.0;
        }
        best.0
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|&v| v as f64 * v as f64).sum::<f64>() / x.len() as f64).sqrt()
    }

    #[test]
    fn the_filter_has_unit_dc_gain_and_is_symmetric() {
        let h = filter();
        let sum: f64 = h.iter().map(|&v| v as f64).sum();
        assert!((sum - 1.0).abs() < 1e-5);
        for n in 0..TAPS {
            assert_eq!(h[n], h[TAPS - 1 - n]);
        }
    }

    #[test]
    fn dot_matches_a_plain_sum() {
        let a: Vec<f32> = (0..37).map(|i| i as f32 * 0.5).collect();
        let b: Vec<f32> = (0..37).map(|i| 1.0 - i as f32 * 0.1).collect();
        let expected: f32 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        assert!((dot(&a, &b) - expected).abs() < 1e-3);
    }

    #[test]
    fn downsampling_keeps_length_frequency_and_delay() {
        let mut down = Downsampler48To16::new();
        let input = sine(1000.0, 48000.0, 4800, 0);
        let mut out = Vec::new();
        let mut buf = [0.0; 160];
        for frame in input.chunks(480) {
            down.process(frame, &mut buf);
            out.extend_from_slice(&buf);
        }
        assert_eq!(out.len(), 1600);
        let steady = &out[200..];
        assert!((peak_frequency(steady, 16000.0) - 1000.0).abs() <= 10.0);
        assert!((rms(steady) - 0.5 / 2f64.sqrt()).abs() < 0.01);
        // Delay: out[n] = in16k[n - 45].
        let reference = sine(1000.0, 16000.0, 1600, 0);
        for n in 200..1600 {
            assert!((out[n] - reference[n - Downsampler48To16::LATENCY_SAMPLES]).abs() < 2e-3, "sample {n}");
        }
    }

    #[test]
    fn downsampling_removes_what_aliases() {
        let mut down = Downsampler48To16::new();
        let input = sine(12000.0, 48000.0, 4800, 0);
        let mut out = Vec::new();
        let mut buf = [0.0; 160];
        for frame in input.chunks(480) {
            down.process(frame, &mut buf);
            out.extend_from_slice(&buf);
        }
        assert!(rms(&out[200..]) < 1e-3, "12 kHz leaks {}", rms(&out[200..]));
    }

    #[test]
    fn upsampling_keeps_length_frequency_and_delay() {
        let mut up = Upsampler16To48::new();
        let input = sine(1000.0, 16000.0, 1600, 0);
        let mut out = Vec::new();
        let mut buf = [0.0; 480];
        for block in input.chunks(160) {
            up.process(block, &mut buf);
            out.extend_from_slice(&buf);
        }
        assert_eq!(out.len(), 4800);
        let steady = &out[600..];
        assert!((peak_frequency(steady, 48000.0) - 1000.0).abs() <= 10.0);
        let reference = sine(1000.0, 48000.0, 4800, 0);
        for n in 600..4800 {
            assert!((out[n] - reference[n - Upsampler16To48::LATENCY_SAMPLES]).abs() < 2e-3, "sample {n}");
        }
    }

    #[test]
    fn a_round_trip_delays_by_270_samples() {
        let mut down = Downsampler48To16::new();
        let mut up = Upsampler16To48::new();
        let input = sine(440.0, 48000.0, 9600, 0);
        let mut low = [0.0; 160];
        let mut frame = [0.0; 480];
        let mut out = Vec::new();
        for block in input.chunks(480) {
            down.process(block, &mut low);
            up.process(&low, &mut frame);
            out.extend_from_slice(&frame);
        }
        let delay = Downsampler48To16::LATENCY_SAMPLES * FACTOR + Upsampler16To48::LATENCY_SAMPLES;
        assert_eq!(delay, 270);
        for n in 1000..9600 {
            assert!((out[n] - input[n - delay]).abs() < 3e-3, "sample {n}");
        }
        assert!((peak_frequency(&out[1000..], 48000.0) - 440.0).abs() <= 10.0);
    }

    #[test]
    fn short_blocks_work() {
        let mut down = Downsampler48To16::new();
        let mut a = [0.0; 3];
        down.process(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0], &mut a);
        let mut up = Upsampler16To48::new();
        let mut b = [0.0; 6];
        up.process(&[1.0, 1.0], &mut b);
    }
}
