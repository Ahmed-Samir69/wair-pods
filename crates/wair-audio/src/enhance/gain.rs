//! Fixed make-up gain (`Enhance/Gain.cs`).

use super::level;
use crate::stage::MicStage;

/// Fixed make-up gain: brings a variant's typical speech back to the loudness of enhancement Off.
pub struct Gain {
    gain: f32,
}

impl Gain {
    pub fn new(db: f32) -> Self {
        Self { gain: level::db_to_gain(db) }
    }
}

impl MicStage for Gain {
    fn process(&mut self, frame: &mut [f32]) {
        frame.iter_mut().for_each(|s| *s *= self.gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_by_its_db() {
        let mut f = [0.25f32, -0.5, 0.0];
        Gain::new(6.0206).process(&mut f);
        assert!((f[0] - 0.5).abs() < 1e-5 && (f[1] + 1.0).abs() < 1e-5 && f[2] == 0.0);
        let mut g = [1.0f32];
        Gain::new(-12.04).process(&mut g);
        assert!((g[0] - 0.25).abs() < 1e-3);
    }
}
