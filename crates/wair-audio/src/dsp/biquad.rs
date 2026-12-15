//! Second-order IIR filter (`Dsp/Biquad.cs`).

use std::f64::consts::PI;

/// Q of a Butterworth (maximally flat) response, and of the cookbook's shelf slope S = 1; the
/// C#'s 0.7071, kept as is.
#[allow(clippy::approx_constant)]
pub const Q_BUTTERWORTH: f32 = 0.7071;

/// Second-order IIR filter, RBJ Audio EQ Cookbook coefficients, transposed direct form II. Shelves
/// take Q like the other shapes (Q = 0.7071 equals the cookbook's shelf slope S = 1).
/// [`Biquad::process`] works in place on any block length. No allocation per call; one caller at
/// a time.
#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: (b0 / a0) as f32,
            b1: (b1 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (a1 / a0) as f32,
            a2: (a2 / a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn low_pass(sample_rate: f32, frequency: f32, q: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        Self::new((1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub fn high_pass(sample_rate: f32, frequency: f32, q: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        Self::new((1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    pub fn peaking(sample_rate: f32, frequency: f32, q: f32, gain_db: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        let a = 10f64.powf(f64::from(gain_db) / 40.0);
        Self::new(1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a)
    }

    pub fn high_shelf(sample_rate: f32, frequency: f32, q: f32, gain_db: f32) -> Self {
        let (cos, alpha) = angle(sample_rate, frequency, q);
        let a = 10f64.powf(f64::from(gain_db) / 40.0);
        let k = 2.0 * a.sqrt() * alpha;
        Self::new(
            a * ((a + 1.0) + (a - 1.0) * cos + k),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - k),
            (a + 1.0) - (a - 1.0) * cos + k,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - k,
        )
    }

    /// Filters the samples in place.
    pub fn process(&mut self, samples: &mut [f32]) {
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

fn angle(sample_rate: f32, frequency: f32, q: f32) -> (f64, f64) {
    let w0 = 2.0 * PI * f64::from(frequency) / f64::from(sample_rate);
    (w0.cos(), w0.sin() / (2.0 * f64::from(q)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    /// |H(e^jw)| in dB from the coefficients.
    fn response_db(f: &Biquad, hz: f64) -> f64 {
        let w = 2.0 * PI * hz / f64::from(RATE);
        let (c1, s1, c2, s2) = (w.cos(), -w.sin(), (2.0 * w).cos(), -(2.0 * w).sin());
        let (b0, b1, b2, a1, a2) = (f64::from(f.b0), f64::from(f.b1), f64::from(f.b2), f64::from(f.a1), f64::from(f.a2));
        let num = ((b0 + b1 * c1 + b2 * c2).powi(2) + (b1 * s1 + b2 * s2).powi(2)).sqrt();
        let den = ((1.0 + a1 * c1 + a2 * c2).powi(2) + (a1 * s1 + a2 * s2).powi(2)).sqrt();
        20.0 * (num / den).log10()
    }

    /// Steady-state gain in dB of a sine through the filter's process().
    fn measured_db(mut f: Biquad, hz: f32) -> f32 {
        let mut x: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / RATE).sin() * 0.5).collect();
        f.process(&mut x);
        let tail = &x[24_000..];
        let rms = (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt();
        20.0 * (rms / (0.5 / 2f32.sqrt())).log10()
    }

    #[test]
    fn low_pass_is_flat_below_and_3_db_down_at_the_corner() {
        let f = Biquad::low_pass(RATE, 1000.0, Q_BUTTERWORTH);
        assert!(response_db(&f, 10.0).abs() < 0.01);
        assert!((response_db(&f, 1000.0) + 3.01).abs() < 0.05);
        // Second order: -40 dB per decade.
        assert!(response_db(&f, 10_000.0) < -38.0);
        assert!((measured_db(f, 1000.0) + 3.01).abs() < 0.1);
    }

    #[test]
    fn high_pass_mirrors_the_low_pass() {
        let f = Biquad::high_pass(RATE, 1000.0, Q_BUTTERWORTH);
        assert!(response_db(&f, 20_000.0).abs() < 0.05);
        assert!((response_db(&f, 1000.0) + 3.01).abs() < 0.05);
        assert!((response_db(&f, 100.0) + 40.0).abs() < 1.0);
        assert!(measured_db(f, 50.0) < -45.0);
    }

    #[test]
    fn peaking_reaches_its_gain_at_the_centre_only() {
        let f = Biquad::peaking(RATE, 3000.0, 0.9, 2.5);
        assert!((response_db(&f, 3000.0) - 2.5).abs() < 0.01);
        assert!(response_db(&f, 30.0).abs() < 0.01);
        let cut = Biquad::peaking(RATE, 275.0, 1.0, -3.0);
        assert!((response_db(&cut, 275.0) + 3.0).abs() < 0.01);
        assert!((measured_db(cut, 275.0) + 3.0).abs() < 0.1);
    }

    #[test]
    fn high_shelf_lifts_the_top_and_leaves_the_bottom() {
        let f = Biquad::high_shelf(RATE, 10_000.0, Q_BUTTERWORTH, 1.5);
        assert!(response_db(&f, 50.0).abs() < 0.01);
        assert!((response_db(&f, 10_000.0) - 0.75).abs() < 0.05);
        assert!((response_db(&f, 23_900.0) - 1.5).abs() < 0.1);
    }

    #[test]
    fn processing_in_blocks_equals_processing_at_once() {
        let x: Vec<f32> = (0..1000).map(|i| ((i * 7919) % 200) as f32 / 100.0 - 1.0).collect();
        let mut whole = x.clone();
        Biquad::peaking(RATE, 500.0, 1.0, 6.0).process(&mut whole);
        let mut blocks = x;
        let mut f = Biquad::peaking(RATE, 500.0, 1.0, 6.0);
        for b in blocks.chunks_mut(37) {
            f.process(b);
        }
        assert_eq!(whole, blocks);
    }

    #[test]
    fn state_flushes_to_zero_in_silence() {
        let mut f = Biquad::low_pass(RATE, 1000.0, Q_BUTTERWORTH);
        let mut x = [1.0f32; 480];
        f.process(&mut x);
        for _ in 0..399 {
            f.process(&mut [0.0; 480]);
        }
        let mut silence = [0.0f32; 480];
        f.process(&mut silence);
        assert_eq!((f.z1, f.z2), (0.0, 0.0));
        assert!(silence.iter().all(|&s| s == 0.0));
    }
}
