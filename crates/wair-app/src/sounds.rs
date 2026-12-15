//! The hotkeys' confirmation sounds (`Sounds.cs`): soft, low chimes in the manner of the AirPods'
//! own noise control tones, synthesized at the output's rate and played by
//! [`wair_win::sound::play`]. On rises a fifth (E4 to B4), Off falls back down it. Standard is one
//! warm G4; Voice Isolation glides down into a pure A4 (focusing in); Wide Spectrum spreads C4, G4
//! and E5 across left, centre and right (opening up). Error is two low, muted taps.

use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cue {
    On,
    Off,
    Standard,
    VoiceIsolation,
    WideSpectrum,
    Error,
}

/// The loudest sample, after normalizing.
const PEAK: f32 = 0.25;

// (frequency ratio, level) per partial.
const WARM: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.18), (3.0, 0.04)];
const SOFT: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.1)];
const PURE: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.04)];
const THUD: &[(f64, f64)] = &[(1.0, 1.0), (2.0, 0.25), (3.0, 0.06)];

struct Voice {
    start: f64,
    freq: f64,
    length: f64,
    gain: f64,
    decay: f64,
    partials: &'static [(f64, f64)],
    pan: f64,
    glide_from: f64,
    glide_time: f64,
}

const fn voice(start: f64, freq: f64, length: f64, gain: f64, decay: f64, partials: &'static [(f64, f64)]) -> Voice {
    Voice { start, freq, length, gain, decay, partials, pan: 0.0, glide_from: 0.0, glide_time: 0.0 }
}

fn score(cue: Cue) -> Vec<Voice> {
    match cue {
        Cue::On => vec![voice(0.0, 329.63, 0.34, 0.8, 0.2, WARM), voice(0.09, 493.88, 0.46, 0.85, 0.26, WARM)],
        Cue::Off => vec![voice(0.0, 493.88, 0.3, 0.7, 0.18, SOFT), voice(0.09, 329.63, 0.44, 0.8, 0.24, SOFT)],
        Cue::Standard => vec![voice(0.0, 392.0, 0.45, 0.9, 0.24, WARM)],
        Cue::VoiceIsolation => vec![Voice { glide_from: 587.33, glide_time: 0.09, ..voice(0.0, 440.0, 0.48, 0.9, 0.26, PURE) }],
        Cue::WideSpectrum => vec![
            voice(0.0, 261.63, 0.56, 0.55, 0.3, WARM),
            Voice { pan: -0.6, ..voice(0.05, 392.0, 0.52, 0.45, 0.28, WARM) },
            Voice { pan: 0.6, ..voice(0.1, 659.25, 0.48, 0.35, 0.24, WARM) },
        ],
        Cue::Error => vec![
            Voice { glide_from: 207.65, glide_time: 0.04, ..voice(0.0, 196.0, 0.16, 0.9, 0.07, THUD) },
            Voice { glide_from: 185.0, glide_time: 0.04, ..voice(0.14, 174.61, 0.22, 0.8, 0.09, THUD) },
        ],
    }
}

/// Interleaved float stereo at `rate`, peak-normalized to [`PEAK`].
pub fn render(cue: Cue, rate: u32) -> Vec<f32> {
    let voices = score(cue);
    let end = voices.iter().map(|v| v.start + v.length).fold(0.0, f64::max);
    let frames = ((end + 0.02) * f64::from(rate)) as usize;
    let (mut left, mut right) = (vec![0f32; frames], vec![0f32; frames]);
    for v in &voices {
        mix(&mut left, &mut right, v, rate);
    }
    let peak = left.iter().chain(&right).fold(0f32, |m, s| m.max(s.abs()));
    let scale = if peak > 0.0 { PEAK / peak } else { 0.0 };
    left.iter().zip(&right).flat_map(|(l, r)| [l * scale, r * scale]).collect()
}

/// Sine partials with an 8 ms raised-cosine attack and an exponential decay (higher partials
/// fade sooner), a 15 ms fade at the end so nothing clicks, an optional pitch glide into the note
/// and an equal-power pan.
fn mix(left: &mut [f32], right: &mut [f32], v: &Voice, rate: u32) {
    const ATTACK: f64 = 0.008;
    const FADE: f64 = 0.015;
    let rate = f64::from(rate);
    let first = (v.start * rate) as usize;
    let count = ((v.length * rate) as usize).min(left.len().saturating_sub(first));
    let angle = (v.pan + 1.0) * PI / 4.0;
    let (gain_left, gain_right) = (angle.cos() * v.gain, angle.sin() * v.gain);
    let mut phases = vec![0f64; v.partials.len()];
    for n in 0..count {
        let t = n as f64 / rate;
        let freq = if v.glide_time > 0.0 && t < v.glide_time {
            v.glide_from + (v.freq - v.glide_from) * (t / v.glide_time * PI / 2.0).sin()
        } else {
            v.freq
        };
        let mut envelope = if t < ATTACK { 0.5 - 0.5 * (PI * t / ATTACK).cos() } else { 1.0 };
        let remaining = v.length - t;
        if remaining < FADE {
            envelope *= remaining / FADE;
        }
        let mut sample = 0.0;
        for (phase, &(ratio, level)) in phases.iter_mut().zip(v.partials) {
            *phase += 2.0 * PI * freq * ratio / rate;
            sample += phase.sin() * level * (-t * (1.0 + 0.6 * (ratio - 1.0)) / v.decay).exp();
        }
        sample *= envelope;
        left[first + n] += (sample * gain_left) as f32;
        right[first + n] += (sample * gain_right) as f32;
    }
}

/// Plays the cue on the default output; returns at once.
pub fn play(cue: Cue) { wair_win::sound::play("hotkey cue", move |rate| render(cue, rate)) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cues_are_short_and_peak_at_a_quarter() {
        for cue in [Cue::On, Cue::Off, Cue::Standard, Cue::VoiceIsolation, Cue::WideSpectrum, Cue::Error] {
            let s = render(cue, 48_000);
            let seconds = s.len() as f32 / 2.0 / 48_000.0;
            assert!(seconds > 0.2 && seconds < 0.7, "{cue:?}: {seconds} s");
            let peak = s.iter().fold(0f32, |m, x| m.max(x.abs()));
            assert!((peak - PEAK).abs() < 1e-4, "{cue:?}: peak {peak}");
            // Ends in silence: no click.
            assert!(s[s.len() - 2..].iter().all(|x| x.abs() < 1e-3), "{cue:?}");
        }
        // Wide Spectrum spreads across the sides.
        let wide = render(Cue::WideSpectrum, 44_100);
        let (l, r): (Vec<f32>, Vec<f32>) = wide.as_chunks::<2>().0.iter().map(|p| (p[0], p[1])).unzip();
        assert_ne!(l, r);
    }
}
