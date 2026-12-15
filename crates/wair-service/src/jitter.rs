//! Jitter buffer for the WPods mic (`native/helper/jitter.cpp`), shared by the service's virtual
//! USB mic. The AirPods send 30 ms of audio per packet, unevenly; every block pushed carries its
//! position on the AirPods' clock. Playout runs a measured delay behind that clock (covering the
//! latest arrival of the last 10 s), holds it by playing up to 0.5 % faster or slower, and conceals
//! only audio that has not arrived when it is due.

// Called by the virtual mic, which the engine (ported later) wires in.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

const RATE: i32 = 48000;
const RING_SIZE: usize = 1 << 15; // ~680 ms
const RING_MASK: i64 = RING_SIZE as i64 - 1;
/// Arrivals the delay is sized from: one late burst keeps the delay up this long, then it eases back.
const WINDOW_SECONDS: f64 = 10.0;
const MARGIN_SECONDS: f64 = 0.002;
const MAX_DELAY_SECONDS: f64 = 0.3;
/// The first seconds of a stream use at least the last stream's spread, at most
/// START_SPREAD_SECONDS (also the first stream's), until the window has seen enough arrivals.
const WARM_UP_SECONDS: f64 = 2.0;
const START_SPREAD_SECONDS: f64 = 0.04;
/// The playhead this far from where it should be jumps there instead of being steered.
const RESYNC_SECONDS: f64 = 0.15;
/// Steering corrects an error over about this long, never changing the rate by more than MAX_RATE_CHANGE.
const STEER_SECONDS: f64 = 2.0;
const MAX_RATE_CHANGE: f64 = 0.005;
/// An arrival this far off the clock seen so far starts a new stream (the AirPods restarted their clock).
const CLOCK_JUMP_SECONDS: f64 = 1.0;
const SHORT_GAP: i32 = RATE * 40 / 1000; // a longer gap is the AirPods' silence, not a dropout
const FADE: i32 = 96; // 2 ms
const HISTORY_LENGTH: usize = 1440; // 30 ms
const PITCH_WINDOW: usize = 480; // 10 ms
const MIN_PERIOD: usize = (RATE / 400) as usize; // 400 Hz
const MAX_PERIOD: usize = (RATE / 66) as usize; // 66 Hz
const VOICED_CORRELATION: f64 = 0.5;
const CONCEAL_HOLD: i32 = RATE * 30 / 1000;
const CONCEAL_DECAY: i32 = RATE * 30 / 1000;
const SILENT_RMS: f32 = 33.0; // -60 dBFS
const PAST: usize = PITCH_WINDOW + MAX_PERIOD + FADE as usize;
const MINUTE_SAMPLES: i32 = RATE * 60;

/// Counters since the last reset (`wpn_jitter_stats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JitterStats {
    pub received: i64,
    pub sent: i64,
    /// Samples played as concealment or silence (no PCM in time).
    pub concealed: i64,
    pub dropouts: i64,
    /// Samples that arrived after their time had passed.
    pub trimmed: i64,
    pub delay_ms: i32,
}

/// Seconds on a monotonic clock; only differences matter.
pub type SecondsClock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn now_seconds() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn conceal_gain(concealed: i32) -> f32 {
    if concealed < CONCEAL_HOLD {
        1.0
    } else {
        (1.0 - ((concealed - CONCEAL_HOLD) as f32 / CONCEAL_DECAY as f32)).max(0.0)
    }
}

/// Smallest (`LARGEST` false) or largest value of the last WINDOW_SECONDS, in O(1) amortized per value.
#[derive(Default)]
struct WindowExtreme<const LARGEST: bool> {
    values: VecDeque<(f64, f64)>,
}

impl<const LARGEST: bool> WindowExtreme<LARGEST> {
    fn clear(&mut self) {
        self.values.clear();
    }

    fn value(&self) -> f64 {
        self.values.front().map_or(0.0, |v| v.1)
    }

    fn add(&mut self, time: f64, v: f64) {
        while let Some(&(_, last)) = self.values.back() {
            if if LARGEST { last <= v } else { last >= v } {
                self.values.pop_back();
            } else {
                break;
            }
        }
        self.values.push_back((time, v));
        while self.values.front().is_some_and(|f| f.0 < time - WINDOW_SECONDS) {
            self.values.pop_front();
        }
    }
}

/// The mic's jitter buffer; every method takes the internal lock, so it is shared by reference.
pub struct Jitter {
    state: Mutex<Box<State>>,
    clock: SecondsClock,
}

impl Default for Jitter {
    fn default() -> Self {
        Self::new()
    }
}

impl Jitter {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(now_seconds))
    }

    /// With the given clock (tests).
    pub fn with_clock(clock: SecondsClock) -> Self {
        let mut state = Box::new(State::new());
        state.clear();
        Self { state: Mutex::new(state), clock }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Box<State>> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A new capture: forgets the stream, keeping its spread (at most START_SPREAD_SECONDS) for the next warm-up.
    pub fn reset(&self) {
        let mut s = self.lock();
        s.start_spread = s.spread.min(START_SPREAD_SECONDS);
        s.clear();
    }

    /// Queues mono 48 kHz PCM whose first sample is at `pos` on the AirPods' clock.
    pub fn push(&self, pcm: &[i16], pos: i64) {
        let mut s = self.lock();
        let now = (self.clock)();
        s.push(now, pcm, pos);
    }

    /// Fills `out` with the samples due now (concealment where none arrived).
    pub fn pull(&self, out: &mut [f32]) {
        let lines = {
            let mut s = self.lock();
            let now = (self.clock)();
            s.pull(now, out)
        };
        for line in lines {
            log::info!(target: "mic", "{line}");
        }
    }

    pub fn stats(&self) -> JitterStats {
        let s = self.lock();
        JitterStats {
            received: s.received,
            sent: s.sent,
            concealed: s.missing,
            dropouts: s.dropouts,
            trimmed: s.late,
            delay_ms: (s.delay * 1000.0).round() as i32,
        }
    }
}

struct State {
    /// Samples by position on the AirPods' clock; a slot holds the position it was written for (-1: none).
    ring: Vec<i16>,
    slot: Vec<i64>,
    /// Arrival clock offsets of the window: the earliest set the clock, the spread to the latest sets the delay.
    earliest: WindowExtreme<false>,
    latest: WindowExtreme<true>,
    anchored: bool,
    /// Anchored since the last pull.
    resync: bool,
    anchored_at: f64,
    start_spread: f64,
    /// The latest pull's, kept for the next stream's warm-up.
    spread: f64,
    delay: f64,
    /// Playhead, in positions on the AirPods' clock.
    play: f64,
    received: i64,
    sent: i64,
    missing: i64,
    dropouts: i64,
    late: i64,
    /// Concealing since the playhead found nothing (or the stream start); `gap` counts up to SHORT_GAP.
    concealing: bool,
    gap: i32,
    blend: i32,
    history: Vec<f32>,
    period: Vec<f32>,
    pitch_scratch: Vec<f32>,
    history_pos: usize,
    period_length: usize,
    period_pos: usize,
    concealed: i32,
    minute_sent: i32,
    minute_dropouts: i32,
    minute_longest: i32,
    minute_late: i64,
}

impl State {
    fn new() -> Self {
        Self {
            ring: vec![0; RING_SIZE],
            slot: vec![-1; RING_SIZE],
            earliest: WindowExtreme::default(),
            latest: WindowExtreme::default(),
            anchored: false,
            resync: false,
            anchored_at: 0.0,
            start_spread: START_SPREAD_SECONDS,
            spread: START_SPREAD_SECONDS,
            delay: 0.0,
            play: 0.0,
            received: 0,
            sent: 0,
            missing: 0,
            dropouts: 0,
            late: 0,
            concealing: true,
            gap: SHORT_GAP,
            blend: FADE,
            history: vec![0.0; HISTORY_LENGTH],
            period: vec![0.0; MAX_PERIOD],
            pitch_scratch: vec![0.0; PAST],
            history_pos: 0,
            period_length: 0,
            period_pos: 0,
            concealed: 0,
            minute_sent: 0,
            minute_dropouts: 0,
            minute_longest: 0,
            minute_late: 0,
        }
    }

    fn clear(&mut self) {
        self.slot.fill(-1);
        self.earliest.clear();
        self.latest.clear();
        self.anchored = false;
        self.resync = false;
        self.play = 0.0;
        self.delay = 0.0;
        self.received = 0;
        self.sent = 0;
        self.missing = 0;
        self.dropouts = 0;
        self.late = 0;
        self.concealing = true;
        self.gap = SHORT_GAP;
        self.blend = FADE;
        self.period_length = 0;
        self.history.fill(0.0);
        self.minute_sent = 0;
        self.minute_dropouts = 0;
        self.minute_longest = 0;
        self.minute_late = 0;
    }

    fn push(&mut self, now: f64, pcm: &[i16], pos: i64) {
        // When the block's first sample was sent, on this PC's clock, plus a constant: only differences matter.
        let offset = now - (pos as f64 / f64::from(RATE));
        if self.anchored && (offset - self.earliest.value()).abs() > CLOCK_JUMP_SECONDS {
            self.earliest.clear();
            self.latest.clear();
            self.anchored = false;
        }
        if !self.anchored {
            // Until the next pull's resync the playhead sits at this block, so the block is kept.
            self.anchored = true;
            self.anchored_at = now;
            self.resync = true;
            self.play = pos as f64;
        }
        self.earliest.add(now, offset);
        self.latest.add(now, offset);
        for (k, &sample) in pcm.iter().enumerate() {
            let p = pos + k as i64;
            if (p as f64) < self.play {
                self.late += 1;
                self.minute_late += 1;
                continue;
            }
            let at = (p & RING_MASK) as usize;
            self.ring[at] = sample;
            self.slot[at] = p;
        }
        self.received += pcm.len() as i64;
    }

    /// Returns the log lines of this pull (at most 4), logged once the lock is released.
    fn pull(&mut self, now: f64, out: &mut [f32]) -> Vec<String> {
        let mut lines = Vec::new();
        let count = out.len();
        let mut step = 1.0;
        if self.anchored {
            // The spread, the samples one pull takes (all of them must have arrived) and a margin.
            self.spread = self.spread_at(now);
            self.delay = (self.spread + (count as f64 / f64::from(RATE)) + MARGIN_SECONDS).min(MAX_DELAY_SECONDS);
            // Where the playhead should be: each sample plays its delay after the earliest arrivals' clock.
            let wanted = (now - self.earliest.value() - self.delay) * f64::from(RATE);
            let error = wanted - self.play;
            // A new clock always jumps: pulls before its first audio moved the playhead by an arbitrary amount.
            if self.resync || error.abs() > RESYNC_SECONDS * f64::from(RATE) {
                self.play = wanted;
                self.resync = false;
            } else {
                step = 1.0 + (error / (STEER_SECONDS * f64::from(RATE))).clamp(-MAX_RATE_CHANGE, MAX_RATE_CHANGE);
            }
        }
        for o in out.iter_mut() {
            *o = if self.anchored {
                self.next()
            } else {
                let v = self.conceal();
                self.remember(v)
            };
            self.play += step;
        }
        self.sent += count as i64;
        self.minute_sent += count as i32;
        if self.minute_sent >= MINUTE_SAMPLES {
            if (self.minute_dropouts > 0 || self.minute_late > 0) && lines.len() < 4 {
                lines.push(format!(
                    "last minute: {} dropouts concealed (longest {} ms), {:.0} ms arrived too late, delay {:.0} ms",
                    self.minute_dropouts,
                    self.minute_longest * 1000 / RATE,
                    self.minute_late as f64 * 1000.0 / f64::from(RATE),
                    self.delay * 1000.0
                ));
            }
            self.minute_sent = 0;
            self.minute_dropouts = 0;
            self.minute_longest = 0;
            self.minute_late = 0;
        }
        lines
    }

    /// Between the earliest and the latest arrivals of the window (the link's unevenness); never
    /// under the starting spread while warming up.
    fn spread_at(&self, now: f64) -> f64 {
        let spread = self.latest.value() - self.earliest.value();
        if now - self.anchored_at < WARM_UP_SECONDS { spread.max(self.start_spread) } else { spread }
    }

    fn has(&self, p: i64) -> bool {
        p >= 0 && self.slot[(p & RING_MASK) as usize] == p
    }

    fn sample(&self, p: i64) -> f32 {
        f32::from(self.ring[(p & RING_MASK) as usize])
    }

    /// The sample at the playhead (cubic over its four neighbours, the edge sample standing in for
    /// one not received), crossfaded out of the concealment after a gap; concealment while it has
    /// not arrived.
    fn next(&mut self) -> f32 {
        let i = self.play.floor() as i64;
        if self.has(i) && self.has(i + 1) {
            let t = (self.play - i as f64) as f32;
            let x1 = self.sample(i);
            let x2 = self.sample(i + 1);
            let x0 = if self.has(i - 1) { self.sample(i - 1) } else { x1 };
            let x3 = if self.has(i + 2) { self.sample(i + 2) } else { x2 };
            let k1 = 0.5 * (x2 - x0);
            let k2 = x0 - (2.5 * x1) + (2.0 * x2) - (0.5 * x3);
            let k3 = (0.5 * (x3 - x0)) + (1.5 * (x1 - x2));
            let mut v = (((k3 * t) + k2) * t + k1) * t + x1;
            if self.concealing {
                self.concealing = false;
                self.blend = 0;
                if self.gap > 0 && self.gap < SHORT_GAP {
                    self.dropouts += 1;
                    self.minute_dropouts += 1;
                    self.minute_longest = self.minute_longest.max(self.gap);
                }
            }
            if self.blend < FADE {
                self.blend += 1;
                let w = self.blend as f32 / (FADE as f32 + 1.0);
                v = (self.conceal() * (1.0 - w)) + (v * w);
            }
            // The cubic overshoots next to full-scale peaks; the virtual mic converts to int16.
            return self.remember(v.clamp(-32768.0, 32767.0));
        }
        if !self.concealing {
            self.concealing = true;
            self.gap = 0;
            self.begin_conceal();
        }
        self.gap = (self.gap + 1).min(SHORT_GAP);
        self.missing += 1;
        let v = self.conceal();
        self.remember(v)
    }

    fn remember(&mut self, v: f32) -> f32 {
        self.history[self.history_pos] = v;
        self.history_pos = (self.history_pos + 1) % HISTORY_LENGTH;
        v
    }

    /// Loops the last pitch period sent (best normalised autocorrelation over 10 ms), or 15 ms when
    /// the sound is not voiced; none for silence. The loop's end is crossfaded into the samples
    /// before its start, so it wraps seamlessly.
    fn begin_conceal(&mut self) {
        self.concealed = 0;
        self.period_pos = 0;
        self.period_length = 0;
        // Oldest first: the last PITCH_WINDOW + MAX_PERIOD + FADE samples sent.
        let first = self.history_pos + HISTORY_LENGTH - PAST;
        for k in 0..PAST {
            self.pitch_scratch[k] = self.history[(first + k) % HISTORY_LENGTH];
        }
        let past = &self.pitch_scratch;
        let recent = &past[PAST - PITCH_WINDOW..];
        let mut energy = 0.0f64;
        for &r in recent {
            energy += f64::from(r * r);
        }
        if (energy / PITCH_WINDOW as f64).sqrt() < f64::from(SILENT_RMS) {
            return;
        }
        let mut best = MIN_PERIOD;
        let mut best_score = f64::MIN;
        for lag in MIN_PERIOD..=MAX_PERIOD {
            let lagged = &past[PAST - PITCH_WINDOW - lag..];
            let mut cross = 0.0f64;
            let mut power = 0.0f64;
            for n in 0..PITCH_WINDOW {
                cross += f64::from(recent[n] * lagged[n]);
                power += f64::from(lagged[n] * lagged[n]);
            }
            let score = if power > 0.0 { cross / (energy * power).sqrt() } else { 0.0 };
            if score > best_score {
                best_score = score;
                best = lag;
            }
        }
        if best_score < VOICED_CORRELATION {
            best = MAX_PERIOD;
        }
        self.period_length = best;
        self.period[..best].copy_from_slice(&past[PAST - best..]);
        let overlap = (best / 4).min(FADE as usize);
        let before = PAST - best - overlap;
        for k in 0..overlap {
            let w = (k + 1) as f32 / (overlap as f32 + 1.0);
            let i = best - overlap + k;
            self.period[i] = (self.period[i] * (1.0 - w)) + (past[before + k] * w);
        }
    }

    fn conceal(&mut self) -> f32 {
        if self.period_length == 0 {
            return 0.0;
        }
        let gain = conceal_gain(self.concealed);
        if gain <= 0.0 {
            self.period_length = 0;
            return 0.0;
        }
        let v = self.period[self.period_pos] * gain;
        self.period_pos = (self.period_pos + 1) % self.period_length;
        self.concealed += 1;
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A clock the test moves by hand.
    struct Clock(AtomicU64);

    impl Clock {
        fn set(&self, s: f64) {
            self.0.store(s.to_bits(), Ordering::SeqCst);
        }
        fn get(&self) -> f64 {
            f64::from_bits(self.0.load(Ordering::SeqCst))
        }
    }

    fn jitter() -> (Jitter, Arc<Clock>) {
        let clock = Arc::new(Clock(AtomicU64::new(100f64.to_bits())));
        let c = clock.clone();
        (Jitter::with_clock(Arc::new(move || c.get())), clock)
    }

    /// A ramp, so each sample says its own position.
    fn ramp(pos: i64, n: usize) -> Vec<i16> {
        (0..n).map(|k| ((pos + k as i64) % 20000) as i16).collect()
    }

    #[test]
    fn unanchored_pull_is_silence() {
        let (j, _) = jitter();
        let mut out = vec![1.0f32; 480];
        j.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0));
        let s = j.stats();
        assert_eq!((s.sent, s.received, s.concealed), (480, 0, 0));
    }

    #[test]
    fn plays_in_order_after_its_delay_even_when_pushed_out_of_order() {
        let (j, clock) = jitter();
        // Three 30 ms blocks, the third arriving before the second.
        clock.set(100.0);
        j.push(&ramp(0, 1440), 0);
        clock.set(100.06);
        j.push(&ramp(2880, 1440), 2880);
        clock.set(100.061);
        j.push(&ramp(1440, 1440), 1440);
        // The first pull jumps the playhead to the clock: (now - earliest - delay) * rate, with the
        // warm-up spread (40 ms) + one pull (10 ms) + margin (2 ms) as the delay.
        clock.set(100.1);
        let mut out = vec![0f32; 480];
        j.pull(&mut out);
        let s = j.stats();
        assert_eq!(s.delay_ms, 52);
        let start = (100.1 - 100.0 - 0.052) * 48000.0;
        assert!((start - 2304.0f64).abs() < 0.001);
        // Past the 2 ms crossfade out of the (silent) concealment, the ramp itself.
        for (k, &v) in out.iter().enumerate().skip(FADE as usize) {
            assert!((f64::from(v) - (start + k as f64)).abs() < 0.01, "sample {k}: {v}");
        }
        assert!(out[0].abs() < 100.0);
        assert_eq!((s.concealed, s.received, s.trimmed), (0, 4320, 0));
    }

    fn tone(pos: i64, n: usize) -> Vec<i16> {
        (0..n).map(|k| ((((pos + k as i64) as f64) * 2.0 * std::f64::consts::PI * 200.0 / 48000.0).sin() * 10000.0) as i16).collect()
    }

    #[test]
    fn underrun_conceals_and_counts_a_dropout() {
        let (j, clock) = jitter();
        // A loud 200 Hz tone, a 20 ms hole (4800..5760), then more, each block on time.
        clock.set(100.0);
        j.push(&tone(0, 4800), 0);
        let mut out = vec![0f32; 480];
        for i in 0..20 {
            clock.set(100.052 + 0.01 * f64::from(i));
            if i == 7 {
                j.push(&tone(5760, 4800), 5760);
            }
            j.pull(&mut out);
        }
        let s = j.stats();
        assert!((958..=962).contains(&s.concealed), "{s:?}");
        assert_eq!(s.dropouts, 1);
        assert_eq!(s.trimmed, 0);
        assert_eq!(s.sent, 9600);
    }

    #[test]
    fn concealment_of_a_tone_repeats_its_period_then_fades_out() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&tone(0, 2400), 0);
        // The delay counts the samples of one pull: 40 + 150 + 2 ms.
        clock.set(100.192);
        let mut out = vec![0f32; 2400 + 4800];
        j.pull(&mut out);
        // Concealment starts at 2400: the tone's 240-sample period (200 Hz) goes on.
        for k in 0..240 {
            assert!((out[2400 + k] - out[2400 + k - 240]).abs() < 300.0, "sample {k}");
        }
        // Held 30 ms, faded out over 30 ms, then silence.
        assert!(out[2400 + 1440 + 100].abs() > 0.0 || out[2400 + 1440 + 200].abs() > 0.0);
        assert!(out[2400 + 2880 + 10..].iter().all(|&v| v == 0.0));
        let concealed = j.stats().concealed;
        assert!((4799..=4801).contains(&concealed), "{concealed}");
    }

    #[test]
    fn silence_is_not_concealed_with_noise() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&[5i16; 1440], 0);
        clock.set(100.102);
        let mut out = vec![0f32; 2880];
        j.pull(&mut out);
        assert!(out[1440..].iter().all(|&v| v == 0.0));
    }

    #[test]
    fn late_samples_are_trimmed() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&ramp(0, 1440), 0);
        clock.set(100.2);
        let mut out = vec![0f32; 480];
        j.pull(&mut out);
        // The playhead is now near 7584, past 1440..2880: that block arrives too late.
        j.push(&ramp(1440, 1440), 1440);
        assert_eq!(j.stats().trimmed, 1440);
        // Positions ahead of the playhead are kept.
        j.push(&ramp(7590, 100), 7590);
        assert_eq!(j.stats().trimmed, 1440);
        assert_eq!(j.stats().received, 1440 + 1440 + 100);
    }

    #[test]
    fn delay_follows_the_spread_and_is_capped() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&ramp(0, 1440), 0);
        // The next block arrives 120 ms late: spread 120 ms.
        clock.set(100.15);
        j.push(&ramp(1440, 1440), 1440);
        let mut out = vec![0f32; 480];
        j.pull(&mut out);
        assert_eq!(j.stats().delay_ms, 120 + 10 + 2);
        // 400 ms late: capped at 300 ms.
        clock.set(100.46);
        j.push(&ramp(2880, 1440), 2880);
        j.pull(&mut out);
        assert_eq!(j.stats().delay_ms, 300);
    }

    #[test]
    fn steering_changes_the_rate_by_at_most_half_a_percent() {
        let (j, clock) = jitter();
        let mut pos = 0;
        // Blocks every 30 ms, on time, for 3 s: past the warm-up the spread is 0.
        for i in 0..100 {
            clock.set(100.0 + 0.03 * f64::from(i));
            j.push(&ramp(pos, 1440), pos);
            pos += 1440;
        }
        clock.set(103.0);
        let mut out = vec![0f32; 480];
        j.pull(&mut out);
        assert_eq!(j.stats().delay_ms, 12);
        // One block 10 ms late: the delay grows by 10 ms and the playhead, now 480 samples behind
        // where it should be, plays faster, at most 0.5 % (no jump under 150 ms).
        clock.set(103.01);
        j.push(&ramp(pos, 1440), pos);
        clock.set(103.03);
        j.pull(&mut out);
        assert_eq!(j.stats().delay_ms, 22);
        let mean = (out[479] - out[0]) / 479.0;
        assert!((mean - 1.005).abs() < 0.0005, "{mean}");
        assert_eq!(j.stats().concealed, 0);
    }

    #[test]
    fn clock_jump_starts_a_new_stream() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&ramp(0, 1440), 0);
        clock.set(100.052);
        let mut out = vec![0f32; 480];
        j.pull(&mut out);
        // The AirPods restarted their clock: position 0 again, 1.5 s later.
        clock.set(101.5);
        j.push(&ramp(0, 1440), 0);
        assert_eq!(j.stats().trimmed, 0, "a new stream keeps its first block");
        clock.set(101.552);
        j.pull(&mut out);
        assert!((out[200] - 200.0).abs() < 0.01, "{}", out[200]);
    }

    #[test]
    fn reset_clears_and_keeps_the_spread_for_warm_up() {
        let (j, clock) = jitter();
        clock.set(100.0);
        j.push(&ramp(0, 1440), 0);
        let mut out = vec![0f32; 480];
        clock.set(100.05);
        j.pull(&mut out);
        j.reset();
        assert_eq!(j.stats(), JitterStats::default());
        // Silence until the next push.
        out.fill(1.0);
        j.pull(&mut out);
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn window_extremes() {
        let mut lo = WindowExtreme::<false>::default();
        let mut hi = WindowExtreme::<true>::default();
        for (t, v) in [(0.0, 5.0), (1.0, 3.0), (2.0, 4.0), (3.0, 7.0)] {
            lo.add(t, v);
            hi.add(t, v);
        }
        assert_eq!((lo.value(), hi.value()), (3.0, 7.0));
        // 3.0 leaves the window after 10 s.
        lo.add(11.5, 6.0);
        assert_eq!(lo.value(), 4.0);
        lo.add(12.5, 6.0);
        assert_eq!(lo.value(), 6.0);
    }
}
