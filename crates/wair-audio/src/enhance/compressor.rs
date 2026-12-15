//! Downward compressor (`Enhance/Compressor.cs`).

use super::level;
use crate::stage::MicStage;

/// Feed-forward downward compressor: RMS detector (10 ms), soft knee, gain smoothed in dB with
/// separate attack and release. No look-ahead, no latency.
pub struct Compressor {
    threshold_db: f32,
    slope: f32,
    knee_db: f32,
    detect: f32,
    attack: f32,
    release: f32,
    /// Detector power at the start of the knee; at or below it the target gain is 0 dB.
    knee_start_power: f32,
    power: f32,
    gain_db: f32,
}

impl Compressor {
    pub fn new(threshold_db: f32, ratio: f32, knee_db: f32, attack_ms: f32, release_ms: f32) -> Self {
        Self {
            threshold_db,
            slope: 1.0 - 1.0 / ratio,
            knee_db,
            detect: level::coefficient(10.0),
            attack: level::coefficient(attack_ms),
            release: level::coefficient(release_ms),
            knee_start_power: 10f32.powf((threshold_db - knee_db / 2.0) / 10.0),
            power: 0.0,
            gain_db: 0.0,
        }
    }

    /// Compresses one sample.
    fn sample(&mut self, x: f32) -> f32 {
        self.power = x * x + self.detect * (self.power - x * x);
        let target_db = if self.power <= self.knee_start_power {
            0.0
        } else {
            self.static_gain_db(level::POWER_DB_PER_LOG2 * (self.power + 1e-12).log2())
        };
        let coefficient = if target_db < self.gain_db { self.attack } else { self.release };
        self.gain_db = target_db + coefficient * (self.gain_db - target_db);
        let wet = x * (self.gain_db * level::LOG2_PER_DB).exp2();
        x + (wet - x)
    }

    /// The static curve: gain in dB for a detector level in dBFS.
    fn static_gain_db(&self, level_db: f32) -> f32 {
        let over = level_db - self.threshold_db;
        if 2.0 * over <= -self.knee_db {
            return 0.0;
        }
        if 2.0 * over < self.knee_db {
            let x = over + self.knee_db / 2.0;
            return -self.slope * x * x / (2.0 * self.knee_db);
        }
        -self.slope * over
    }
}

impl MicStage for Compressor {
    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            *s = self.sample(*s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::FRAME;

    fn settle(c: &mut Compressor, level_db: f32) -> f32 {
        let x = level::db_to_gain(level_db);
        let mut f = [x; FRAME];
        for _ in 0..200 {
            f = [x; FRAME];
            c.process(&mut f);
        }
        20.0 * (f[FRAME - 1] / x).log10()
    }

    #[test]
    fn static_curve_has_a_soft_knee() {
        let c = Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0);
        let slope = 1.0 - 1.0 / 2.5;
        assert_eq!(c.static_gain_db(-40.0), 0.0);
        assert_eq!(c.static_gain_db(-32.0), 0.0); // start of the knee
        assert!((c.static_gain_db(-28.0) + slope * 4.0 * 4.0 / 16.0).abs() < 1e-6);
        // End of the knee meets the straight line.
        assert!((c.static_gain_db(-24.0) + slope * 4.0).abs() < 1e-5);
        assert!((c.static_gain_db(-10.0) + slope * 18.0).abs() < 1e-5);
        // Continuous across the knee.
        for i in 0..200 {
            let l = -40.0 + i as f32 * 0.1;
            assert!((c.static_gain_db(l) - c.static_gain_db(l + 0.01)).abs() < 0.01);
        }
    }

    #[test]
    fn steady_level_settles_on_the_static_curve() {
        let mut c = Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0);
        assert!((settle(&mut c, -10.0) + 0.6 * 18.0).abs() < 0.05);
        // Below the knee: untouched once released.
        let mut quiet = Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0);
        assert!(settle(&mut quiet, -40.0).abs() < 1e-4);
    }

    #[test]
    fn releases_back_to_unity() {
        let mut c = Compressor::new(-28.0, 2.5, 8.0, 5.0, 150.0);
        settle(&mut c, -6.0);
        assert!(settle(&mut c, -50.0).abs() < 0.01);
    }
}
