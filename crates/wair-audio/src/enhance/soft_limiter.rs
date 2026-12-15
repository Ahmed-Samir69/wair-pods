//! The float to 16-bit conversion at the end of the mic pipeline (`SoftLimiter.cs`).

const KNEE: f32 = 0.707_945_78; // -3 dBFS
const HEADROOM: f32 = 1.0 - KNEE;
const FULL_SCALE: f32 = 32767.0;

/// The single float -> 16-bit conversion at the end of the mic pipeline. Samples up to the knee
/// (-3 dBFS) pass unchanged; above it a tanh curve bends them smoothly towards full scale (value and
/// slope match at the knee, so no kink), and the output never reaches 0 dBFS, so decoder overshoot,
/// make-up gain or denoiser peaks are never hard-clipped. Memoryless: no latency, no pumping. Speech
/// normally peaks below -3 dBFS, so it stays untouched.
pub fn to_pcm16(sample: f32) -> i16 {
    let magnitude = sample.abs();
    let sample = if magnitude > KNEE { (KNEE + HEADROOM * ((magnitude - KNEE) / HEADROOM).tanh()).copysign(sample) } else { sample };
    (sample * FULL_SCALE).round_ties_even() as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn below_the_knee_is_a_plain_conversion() {
        assert_eq!(to_pcm16(0.0), 0);
        assert_eq!(to_pcm16(0.5), 16384); // 16383.5 rounds to even
        assert_eq!(to_pcm16(-0.25), -8192);
        assert_eq!(to_pcm16(KNEE), (KNEE * FULL_SCALE).round() as i16);
        // Ties round to even, like MathF.Round.
        assert_eq!(to_pcm16(0.5 / FULL_SCALE), 0);
        assert_eq!(to_pcm16(1.5 / FULL_SCALE), 2);
    }

    #[test]
    fn above_the_knee_bends_below_full_scale() {
        let mut last = to_pcm16(KNEE);
        for i in 1..=200 {
            let x = KNEE + i as f32 * 0.01;
            let y = to_pcm16(x);
            assert!(y >= last, "{x} -> {y}");
            assert_eq!(to_pcm16(-x), -y);
            last = y;
        }
        assert!(to_pcm16(1.0) < 32767 && to_pcm16(1.0) > 30_000);
        assert!(to_pcm16(1000.0) > 32_000 && to_pcm16(-1000.0) == -to_pcm16(1000.0));
        assert_eq!(to_pcm16(f32::NAN), 0);
    }

    #[test]
    fn no_kink_at_the_knee() {
        let below = to_pcm16(KNEE - 0.001) as i32;
        let above = to_pcm16(KNEE + 0.001) as i32;
        assert!((above - below - 66).abs() <= 1, "{below} {above}");
    }
}
