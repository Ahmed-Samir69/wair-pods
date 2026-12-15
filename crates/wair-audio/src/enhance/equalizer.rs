//! Static EQ (`Enhance/Equalizer.cs`).

use crate::dsp::biquad::Biquad;
use crate::stage::MicStage;

/// Static EQ: a cascade of biquads (high-pass, shelves, peaks) applied in order. IIR, no latency.
pub struct Equalizer {
    filters: Vec<Biquad>,
}

impl Equalizer {
    pub fn new(filters: Vec<Biquad>) -> Self {
        Self { filters }
    }
}

impl MicStage for Equalizer {
    fn process(&mut self, frame: &mut [f32]) {
        for f in &mut self.filters {
            f.process(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::biquad::Q_BUTTERWORTH;
    use crate::stage::FRAME;

    #[test]
    fn applies_its_filters_in_order() {
        let x: Vec<f32> = (0..FRAME).map(|i| ((i * 31) % 17) as f32 / 8.5 - 1.0).collect();
        let mut expected = x.clone();
        let mut a = Biquad::high_pass(48_000.0, 80.0, Q_BUTTERWORTH);
        let mut b = Biquad::peaking(48_000.0, 3500.0, 0.9, 2.5);
        a.process(&mut expected);
        b.process(&mut expected);
        let mut eq = Equalizer::new(vec![Biquad::high_pass(48_000.0, 80.0, Q_BUTTERWORTH), Biquad::peaking(48_000.0, 3500.0, 0.9, 2.5)]);
        let mut got = x;
        eq.process(&mut got);
        assert_eq!(got, expected);
    }
}
