//! Level conversions and envelope time constants shared by the enhancement blocks, 48 kHz
//! (`Enhance/Level.cs`).

pub const SAMPLE_RATE: f32 = 48_000.0;

/// dB of a power from its log2 (10 * log10(2)). Both constants are the same f32 as the C#'s
/// 3.01029996f and 0.166096404f.
pub const POWER_DB_PER_LOG2: f32 = 3.010_3;
/// log2 of a gain from its dB (log2(10) / 20).
pub const LOG2_PER_DB: f32 = 0.166_096_4;

pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Power (mean square) to dBFS, floored at -120 dBFS.
pub fn power_to_db(power: f32) -> f32 {
    10.0 * (power + 1e-12).log10()
}

/// One-pole smoothing coefficient for a time constant in ms at 48 kHz per sample.
pub fn coefficient(ms: f32) -> f32 {
    (-1.0 / (ms * 0.001 * SAMPLE_RATE)).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_agree() {
        assert!((db_to_gain(-6.0206) - 0.5).abs() < 1e-5);
        assert!((power_to_db(0.01) + 20.0).abs() < 1e-4);
        assert!((power_to_db(0.0) + 120.0).abs() < 1e-3);
        assert!((POWER_DB_PER_LOG2 * 0.25f32.log2() - power_to_db(0.25)).abs() < 1e-4);
        assert!(((-6.0 * LOG2_PER_DB).exp2() - db_to_gain(-6.0)).abs() < 1e-6);
    }

    #[test]
    fn coefficient_decays_by_e_over_the_time_constant() {
        let c = coefficient(10.0);
        assert!((c.powi(480) - (-1f32).exp()).abs() < 1e-4);
    }
}
