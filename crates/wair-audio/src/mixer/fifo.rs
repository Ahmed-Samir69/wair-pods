//! One source's FIFO and interpolator (`mixer.cpp`'s `Source`, without its stream): frames in the
//! output's channel layout at the source's rate, read by a cubic (Catmull-Rom) interpolator whose
//! step a PI loop trims to hold the FIFO just above empty, with a per-source gain ramp.

use super::MicFeed;
use super::format::{Format, mix_matrix, read_sample};

/// FIFO low point kept this far above empty (unseen scheduling jitter).
pub(crate) const MARGIN_SECONDS: f64 = 0.002;
/// Low point observation window = control loop update interval.
pub(crate) const WINDOW_SECONDS: f64 = 0.25;
/// 1/s: a fill error decays with a ~5 s time constant.
pub(crate) const KP: f64 = 0.2;
/// 1/s^2: critically damped drift integrator.
pub(crate) const KI: f64 = KP * KP / 4.0;
/// The ratio stays within +-0.5% of nominal (< 9 cents).
pub(crate) const MAX_ADJUST: f64 = 0.005;
/// A full-scale gain change takes 10 ms.
pub(crate) const RAMP_SECONDS: f64 = 0.01;

/// What a source needs of the output it plays to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OutputLayout {
    pub channels: u32,
    pub rate: u32,
    /// Engine period, frames.
    pub period: u32,
    /// Frames kept queued: one period.
    pub fill: u32,
}

/// Where a source's frames come from as the FIFO sees them.
pub(crate) enum Input<'a> {
    /// Interleaved samples in the FIFO's capture format.
    Bytes(&'a [u8]),
    /// Mono float (the direct source).
    Floats(&'a [f32]),
}

#[derive(Default)]
pub(crate) struct Fifo {
    /// The capture stream's format.
    format: Format,
    capture_period: u32,
    buffer_frames: u32,
    /// Output channels = FIFO frame width.
    channels: usize,
    /// Float32 with the output's channel count: copied as is.
    direct: bool,
    matrix: Vec<f32>,
    ring: Vec<f32>,
    mask: u64,
    /// Next frame written.
    head: u64,
    /// Oldest frame kept (`pos - 1` while playing).
    tail: u64,
    /// Interpolator: frame index + fraction.
    pos: u64,
    frac: f64,
    playing: bool,
    rate: f64,
    /// Source rate / output rate.
    nominal: f64,
    /// Source frames per output frame.
    step: f64,
    integral: f64,
    margin: f64,
    prime: u64,
    overflow: u64,
    window_length: u32,
    window_frames: u32,
    low: f64,
    window_clean: bool,
    gain: f32,
    ramp_step: f32,
    /// The direct source: pulls from the mic feed.
    pulls: bool,
    /// The direct source: one pass's pull.
    pulled: Vec<f32>,
}

impl Fifo {
    /// `format`: the capture stream's; `capture_period`: frames per capture packet;
    /// `buffer_frames`: the capture buffer.
    pub fn configure(&mut self, format: Format, capture_period: u32, buffer_frames: u32, output: &OutputLayout) {
        self.format = format;
        self.capture_period = capture_period;
        self.buffer_frames = buffer_frames;
        self.retarget(output);
    }

    /// The direct source: mono 48 kHz float from the mic feed (int16 scale, normalized on the way in).
    pub fn configure_direct(&mut self, output: &OutputLayout) {
        self.pulls = true;
        self.format = Format { channels: 1, rate: 48_000, mask: 0, bits: 32, float: true };
        self.retarget(output);
    }

    pub fn pulls(&self) -> bool { self.pulls }

    #[cfg(test)]
    pub fn playing(&self) -> bool { self.playing }

    #[cfg(test)]
    pub fn step(&self) -> f64 { self.step }

    #[cfg(test)]
    pub fn prime(&self) -> u64 { self.prime }

    /// (Re)builds everything that depends on the output (an output switch keeps the capture
    /// stream): channel map, rate ratio, prime levels; the FIFO starts empty, primes again and
    /// fades in, and drift is learned anew.
    pub fn retarget(&mut self, output: &OutputLayout) {
        self.channels = output.channels as usize;
        self.direct = self.format.float && self.format.channels == output.channels;
        self.matrix = if self.direct { Vec::new() } else { mix_matrix(&self.format, output.channels) };
        self.rate = f64::from(self.format.rate);
        self.nominal = self.rate / f64::from(output.rate);
        self.step = self.nominal;
        self.integral = 0.0;
        // Capture adds a packet at a time and render takes up to a period at a time, so the fill
        // swings by about both periods; play from margin above that and let the control loop find
        // the real low point.
        let burst = f64::from(self.capture_period) + f64::from(output.period) * self.nominal;
        self.margin = MARGIN_SECONDS * self.rate;
        self.prime = (burst + self.margin).ceil() as u64;
        self.overflow = self.prime + burst.ceil() as u64;
        self.window_length = (WINDOW_SECONDS * f64::from(output.rate)) as u32;
        self.ramp_step = (1.0 / (RAMP_SECONDS * f64::from(output.rate))) as f32;
        let capacity = (u64::from(self.format.rate) + u64::from(self.buffer_frames)).next_power_of_two();
        self.mask = capacity - 1;
        self.ring = vec![0.0; capacity as usize * self.channels];
        self.head = 0;
        self.tail = 0;
        self.pos = 1;
        self.frac = 0.0;
        self.playing = false;
        self.gain = 0.0;
        if self.pulls {
            // Filled on demand (pull), so it plays at once and never under- or overflows; no
            // control loop, as the jitter buffer absorbs arrival jitter and drift.
            self.playing = true;
            self.pulled = vec![0.0; (f64::from(output.fill) * self.nominal).ceil() as usize + 8];
        }
        self.start_window();
    }

    /// Adds `frames` output frames of this source into `out` (scratch: at least `frames` x
    /// channels floats), at `target` gain (linear), ramped.
    pub fn add(&mut self, out: &mut [f32], frames: u32, scratch: &mut [f32], target: f32, mic: Option<&dyn MicFeed>) {
        if self.pulls
            && let Some(mic) = mic
        {
            self.pull(frames, mic);
        }
        let channels = self.channels;
        let mut produced = 0usize;
        let mut underrun = false;
        if self.playing {
            while produced < frames as usize {
                // Written this way round: at 3+ source frames per output frame the position can pass the head.
                if self.pos + 3 > self.head {
                    underrun = true;
                    break;
                }
                let x0 = self.frame_start(self.pos - 1);
                let x1 = self.frame_start(self.pos);
                let x2 = self.frame_start(self.pos + 1);
                let x3 = self.frame_start(self.pos + 2);
                let t = self.frac as f32;
                let y = &mut scratch[produced * channels..(produced + 1) * channels];
                for (c, y) in y.iter_mut().enumerate() {
                    let (p0, p1, p2, p3) = (self.ring[x0 + c], self.ring[x1 + c], self.ring[x2 + c], self.ring[x3 + c]);
                    let k1 = 0.5 * (p2 - p0);
                    let k2 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                    let k3 = 0.5 * (p3 - p0) + 1.5 * (p1 - p2);
                    *y = ((k3 * t + k2) * t + k1) * t + p1;
                }
                self.frac += self.step;
                let whole = self.frac.floor();
                self.pos += whole as u64;
                self.frac -= whole;
                produced += 1;
            }
            self.tail = self.pos.min(self.head).wrapping_sub(1);
            if underrun {
                // Silence for this source only until primed again; it then fades in from 0.
                self.playing = false;
                self.window_clean = false;
            } else {
                self.low = self.low.min(self.head.wrapping_sub(self.pos) as f64 - self.frac);
            }
        }
        let mut gain = self.gain;
        for f in 0..produced {
            gain = target.max(gain - self.ramp_step).min(gain + self.ramp_step);
            let y = &scratch[f * channels..(f + 1) * channels];
            let o = &mut out[f * channels..(f + 1) * channels];
            for (o, y) in o.iter_mut().zip(y) {
                *o += gain * y;
            }
        }
        self.gain = if underrun { 0.0 } else { gain };
        self.window_frames += frames;
        if self.window_frames >= self.window_length {
            if self.window_clean && !self.pulls {
                // PI on the window's low point: above the margin = too much latency, so read slightly faster.
                let error = (self.low - self.margin) / self.rate;
                self.integral = (self.integral + KI * WINDOW_SECONDS * error).clamp(-MAX_ADJUST, MAX_ADJUST);
                self.step = self.nominal * (1.0 + (KP * error + self.integral).clamp(-MAX_ADJUST, MAX_ADJUST));
            }
            self.start_window();
        }
    }

    /// Moves frames into the FIFO; `silent`: a silent packet (zeros, data not read).
    pub fn push(&mut self, input: Input<'_>, frames: u32, silent: bool) {
        let capacity = self.mask + 1;
        let frames64 = u64::from(frames);
        if self.head.wrapping_sub(self.tail).wrapping_add(frames64) > capacity {
            self.tail = self.head + frames64 - capacity;
            if self.pos <= self.tail {
                self.pos = self.tail + 1;
                self.frac = 0.0;
            }
        }
        let channels = self.channels;
        let inputs = self.format.channels as usize;
        for f in 0..frames as usize {
            let start = self.frame_start(self.head + f as u64);
            let sample = |i: usize| match &input {
                Input::Bytes(data) => read_sample(data, i, &self.format),
                Input::Floats(data) => data[i],
            };
            if silent {
                self.ring[start..start + channels].fill(0.0);
            } else if self.direct {
                for c in 0..channels {
                    let s = sample(f * channels + c);
                    self.ring[start + c] = s;
                }
            } else {
                for o in 0..channels {
                    let mut sum = 0.0;
                    for c in 0..inputs {
                        sum += self.matrix[o * inputs + c] * sample(f * inputs + c);
                    }
                    self.ring[start + o] = sum;
                }
            }
        }
        self.head += frames64;
        let primed_or_overflowed =
            if self.playing { self.head.wrapping_sub(self.pos) > self.overflow } else { self.head.wrapping_sub(self.tail) > self.prime };
        if primed_or_overflowed {
            // Primed, or overflowed (e.g. after a stall).
            self.restart();
        }
    }

    fn frame_start(&self, index: u64) -> usize { (index & self.mask) as usize * self.channels }

    fn start_window(&mut self) {
        self.window_frames = 0;
        self.low = f64::INFINITY;
        self.window_clean = self.playing;
    }

    /// The direct source: pulls exactly the frames the interpolator reads for `frames` output
    /// frames (up to its position after them + 2 ahead, plus 1 of rounding slack), so the FIFO
    /// adds ~4 samples of delay.
    fn pull(&mut self, frames: u32, mic: &dyn MicFeed) {
        let end = self.pos as f64 + self.frac + f64::from(frames) * self.step;
        let needed = end as u64 + 4;
        if needed <= self.head {
            return;
        }
        let count = (needed - self.head).min(self.pulled.len() as u64) as usize;
        let mut pulled = std::mem::take(&mut self.pulled);
        mic.pull(&mut pulled[..count]);
        for s in &mut pulled[..count] {
            *s *= 1.0 / 32768.0;
        }
        self.push(Input::Floats(&pulled[..count]), count as u32, false);
        self.pulled = pulled;
    }

    /// Plays from `prime` frames before the newest one; anything older is dropped.
    fn restart(&mut self) {
        self.pos = self.head - self.prime;
        self.frac = 0.0;
        self.tail = self.pos - 1;
        self.playing = true;
        self.start_window();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const OUT: OutputLayout = OutputLayout { channels: 2, rate: 48_000, period: 480, fill: 480 };

    fn float(channels: u32, rate: u32) -> Format { Format { channels, rate, mask: 0, bits: 32, float: true } }

    fn bytes(samples: &[f32]) -> Vec<u8> { samples.iter().flat_map(|s| s.to_le_bytes()).collect() }

    /// Pushes `frames` stereo frames of a constant and renders `frames` output frames.
    fn cycle(fifo: &mut Fifo, value: f32, frames: u32, gain: f32) -> Vec<f32> {
        let data = bytes(&vec![value; frames as usize * 2]);
        fifo.push(Input::Bytes(&data), frames, false);
        let mut out = vec![0.0; frames as usize * 2];
        let mut scratch = vec![0.0; frames as usize * 2];
        fifo.add(&mut out, frames, &mut scratch, gain, None);
        out
    }

    #[test]
    fn primes_before_playing_then_fades_in() {
        let mut fifo = Fifo::default();
        fifo.configure(float(2, 48_000), 480, 4800, &OUT);
        // burst = 480 + 480, margin = 96: prime at 1056 frames.
        assert_eq!(fifo.prime(), 1056);
        let out = cycle(&mut fifo, 0.5, 480, 1.0);
        assert!(!fifo.playing());
        assert!(out.iter().all(|&s| s == 0.0));
        cycle(&mut fifo, 0.5, 480, 1.0);
        let out = cycle(&mut fifo, 0.5, 480, 1.0);
        assert!(fifo.playing());
        // The gain ramps over 10 ms (480 frames at 48 kHz): the first frame is 1/480 of the way.
        assert!((out[0] - 0.5 / 480.0).abs() < 1e-6, "{}", out[0]);
        let out = cycle(&mut fifo, 0.5, 480, 1.0);
        assert!((out[958] - 0.5).abs() < 1e-5);
        assert!((out[959] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn an_underrun_silences_until_primed_again() {
        let mut fifo = Fifo::default();
        fifo.configure(float(2, 48_000), 480, 4800, &OUT);
        for _ in 0..4 {
            cycle(&mut fifo, 0.25, 480, 1.0);
        }
        assert!(fifo.playing());
        let mut out = vec![0.0; 4800 * 2];
        let mut scratch = vec![0.0; 4800 * 2];
        fifo.add(&mut out, 4800, &mut scratch, 1.0, None);
        assert!(!fifo.playing());
        // Played what it had, then silence.
        assert!(out[..200].iter().any(|&s| s != 0.0));
        assert!(out[out.len() - 10..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn the_cubic_interpolator_passes_a_ramp_through_at_half_rate() {
        // A 24 kHz mono source played at 48 kHz: a linear ramp stays linear.
        let out_layout = OutputLayout { channels: 1, rate: 48_000, period: 480, fill: 480 };
        let mut fifo = Fifo::default();
        fifo.configure(float(1, 24_000), 240, 2400, &out_layout);
        let ramp: Vec<f32> = (0..2000).map(|i| i as f32 * 0.0001).collect();
        fifo.push(Input::Bytes(&bytes(&ramp)), 2000, false);
        assert!(fifo.playing());
        let mut out = vec![0.0; 600];
        let mut scratch = vec![0.0; 600];
        // Skip the ramp-in of the gain: unity at once is not possible, so compare differences
        // after the 10 ms ramp.
        fifo.add(&mut out, 600, &mut scratch, 1.0, None);
        let d: Vec<f32> = out[500..599].windows(2).map(|w| w[1] - w[0]).collect();
        assert!(d.iter().all(|&x| (x - 0.00005).abs() < 1e-6), "{d:?}");
    }

    #[test]
    fn channels_are_mapped_into_the_output_layout() {
        let mut fifo = Fifo::default();
        // 16-bit mono into the stereo output: both channels get it.
        fifo.configure(Format { channels: 1, rate: 48_000, mask: 0, bits: 16, float: false }, 480, 4800, &OUT);
        let data: Vec<u8> = vec![16384i16; 2000].iter().flat_map(|s| s.to_le_bytes()).collect();
        fifo.push(Input::Bytes(&data), 2000, false);
        let mut out = vec![0.0; 960 * 2];
        let mut scratch = vec![0.0; 960 * 2];
        fifo.add(&mut out, 960, &mut scratch, 1.0, None);
        assert!((out[1900] - 0.5).abs() < 1e-5 && (out[1901] - 0.5).abs() < 1e-5);
    }

    #[test]
    fn excess_latency_speeds_the_reader_up() {
        let mut fifo = Fifo::default();
        fifo.configure(float(2, 48_000), 480, 48_000, &OUT);
        // The fill swings around the prime level, far above the margin: after a window (25
        // passes of 480 frames) the step rises.
        let data = bytes(&vec![0.1; 9600 * 2]);
        fifo.push(Input::Bytes(&data), 9600, false);
        let mut out = vec![0.0; 480 * 2];
        let mut scratch = vec![0.0; 480 * 2];
        let packet = bytes(&[0.1; 480 * 2]);
        for _ in 0..30 {
            fifo.push(Input::Bytes(&packet), 480, false);
            fifo.add(&mut out, 480, &mut scratch, 1.0, None);
        }
        assert!(fifo.step() > 1.0 && fifo.step() <= 1.0 + MAX_ADJUST, "{}", fifo.step());
    }

    struct Ramp(Mutex<f32>);
    impl MicFeed for Ramp {
        fn set_direct_listener(&self, _: bool) {}
        fn open_direct(&self) {}
        fn close_direct(&self) {}
        fn pull(&self, out: &mut [f32]) {
            let mut v = self.0.lock().unwrap();
            for s in out {
                *s = *v;
                *v += 1.0;
            }
        }
    }

    #[test]
    fn the_direct_source_pulls_on_demand_and_plays_at_once() {
        let out_layout = OutputLayout { channels: 1, rate: 48_000, period: 480, fill: 480 };
        let mut fifo = Fifo::default();
        fifo.configure_direct(&out_layout);
        assert!(fifo.playing());
        let mic = Ramp(Mutex::new(0.0));
        let mut out = vec![0.0; 480];
        let mut scratch = vec![0.0; 480];
        fifo.add(&mut out, 480, &mut scratch, 1.0, Some(&mic));
        // Pulled what the interpolator reads: up to position 481, plus 4.
        assert_eq!(*mic.0.lock().unwrap(), 485.0);
        assert!(fifo.playing());
        out.fill(0.0);
        fifo.add(&mut out, 480, &mut scratch, 1.0, Some(&mic));
        assert_eq!(*mic.0.lock().unwrap(), 965.0);
        // int16 scale, normalized: the last frame read is at position 960.
        let last = out[479] * 32768.0;
        assert!((last - 960.0).abs() < 0.01, "{last}");
    }

    #[test]
    fn a_gain_change_ramps_and_a_silent_packet_reads_as_zeros() {
        let mut fifo = Fifo::default();
        fifo.configure(float(2, 48_000), 480, 4800, &OUT);
        for _ in 0..6 {
            cycle(&mut fifo, 0.5, 480, 1.0);
        }
        let out = cycle(&mut fifo, 0.5, 480, 0.0);
        // From 1 toward 0 by 1/480 per frame.
        assert!((out[0] - 0.5 * (1.0 - 1.0 / 480.0)).abs() < 1e-5);
        assert!(out[958].abs() < 1e-5);
        let mut fifo = Fifo::default();
        fifo.configure(float(2, 48_000), 480, 4800, &OUT);
        fifo.push(Input::Bytes(&[]), 2000, true);
        let mut out = vec![1.0; 960];
        let mut scratch = vec![0.0; 960];
        fifo.add(&mut out, 480, &mut scratch, 1.0, None);
        assert!(out.iter().all(|&s| s == 1.0));
    }
}
