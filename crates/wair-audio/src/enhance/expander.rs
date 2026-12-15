//! Downward expander (`Enhance/Expander.cs`).

use super::level;
use crate::stage::MicStage;

/// Downward expander (noise floor guard): an RMS detector (10 ms) feeds an envelope in dB with
/// instant attack, a hold and a release at a fixed dB/s rate; below the threshold the signal is
/// pushed down by (ratio - 1) dB per dB, never more than the floor. Speech above the threshold
/// passes untouched; the hiss between words sinks by up to the floor depth. No latency.
pub struct Expander {
    threshold_db: f32,
    ratio_minus_one: f32,
    floor_db: f32,
    hold_samples: i32,
    release_db_per_sample: f32,
    detect: f32,
    power: f32,
    envelope_db: f32,
    /// Detector power (+ floor) the envelope was last set from; the envelope stays at its dB while
    /// holding.
    envelope_power: f32,
    hold: i32,
}

impl Expander {
    pub const DEFAULT_RATIO: f32 = 2.0;
    pub const DEFAULT_FLOOR_DB: f32 = -15.0;
    pub const DEFAULT_HOLD_MS: f32 = 100.0;
    pub const DEFAULT_RELEASE_DB_PER_SECOND: f32 = 100.0;

    pub fn new(threshold_db: f32, ratio: f32, floor_db: f32, hold_ms: f32, release_db_per_second: f32) -> Self {
        Self {
            threshold_db,
            ratio_minus_one: ratio - 1.0,
            floor_db,
            hold_samples: (hold_ms * level::SAMPLE_RATE / 1000.0) as i32,
            release_db_per_sample: release_db_per_second / level::SAMPLE_RATE,
            detect: level::coefficient(10.0),
            power: 0.0,
            envelope_db: -120.0,
            envelope_power: 0.0,
            hold: 0,
        }
    }
}

impl MicStage for Expander {
    fn process(&mut self, frame: &mut [f32]) {
        for s in frame.iter_mut() {
            let x = *s;
            self.power = x * x + self.detect * (self.power - x * x);
            let power = self.power + 1e-12;
            if self.hold > 0 && power < self.envelope_power {
                // Holding below the envelope: the level in dB is not needed.
                self.hold -= 1;
            } else {
                // Holding at or above the envelope power means the level in dB is at or above the
                // envelope (attack).
                let level_db = level::POWER_DB_PER_LOG2 * power.log2();
                if level_db >= self.envelope_db {
                    self.envelope_db = level_db;
                    self.envelope_power = power;
                    self.hold = self.hold_samples;
                } else {
                    self.envelope_db = level_db.max(self.envelope_db - self.release_db_per_sample);
                }
            }
            let under_db = self.envelope_db - self.threshold_db;
            if under_db < 0.0 {
                *s = x * ((under_db * self.ratio_minus_one).max(self.floor_db) * level::LOG2_PER_DB).exp2();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stage::FRAME;

    fn expander() -> Expander {
        Expander::new(-48.0, 2.0, -10.0, Expander::DEFAULT_HOLD_MS, Expander::DEFAULT_RELEASE_DB_PER_SECOND)
    }

    /// Gain in dB at the end of `frames` frames of a constant level.
    fn run(e: &mut Expander, level_db: f32, frames: usize) -> f32 {
        let x = level::db_to_gain(level_db);
        let mut f = [x; FRAME];
        for _ in 0..frames {
            f = [x; FRAME];
            e.process(&mut f);
        }
        20.0 * (f[FRAME - 1] / x).log10()
    }

    #[test]
    fn static_curve_is_ratio_below_threshold_and_never_past_the_floor() {
        assert_eq!(run(&mut expander(), -30.0, 50), 0.0);
        assert!((run(&mut expander(), -50.0, 50) + 2.0).abs() < 0.01);
        assert!((run(&mut expander(), -54.0, 50) + 6.0).abs() < 0.01);
        assert!((run(&mut expander(), -70.0, 50) + 10.0).abs() < 0.01);
        let mut ratio3 = Expander::new(-48.0, 3.0, -15.0, 100.0, 100.0);
        assert!((run(&mut ratio3, -52.0, 50) + 8.0).abs() < 0.01);
    }

    #[test]
    fn holds_then_releases_at_its_rate() {
        let mut e = expander();
        run(&mut e, -20.0, 20);
        // Within the 100 ms hold the envelope stays at -20 dBFS: no reduction.
        assert_eq!(run(&mut e, -80.0, 9), 0.0);
        // Then it falls at 100 dB/s: from -20 to the threshold takes 280 ms more, so at 300 ms
        // it is still above it.
        assert_eq!(run(&mut e, -80.0, 20), 0.0);
        // 600 ms in: well below the threshold, at the floor.
        assert!((run(&mut e, -80.0, 30) + 10.0).abs() < 0.01);
    }
}
