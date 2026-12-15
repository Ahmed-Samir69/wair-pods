//! The mixer's direct source of WPods' own mic (`Mixer.cs` `Written` -> `wpn_mixer_push_mic`): the
//! processed mic PCM goes into a jitter buffer while the mixer engine has the direct source open,
//! and the engine pulls it from there.

use std::sync::atomic::{AtomicBool, Ordering};

/// The WPods mic's jitter buffer ([`wair_core::jitter::Jitter`], `native/helper/jitter.cpp`): one
/// producer (push), one consumer (pull), real-time safe.
pub trait JitterBuffer: Send + Sync {
    /// Empties it (the direct source opened).
    fn reset(&self);
    /// Queues mono 48 kHz PCM whose first sample is at `position` on the AirPods' clock.
    fn push(&self, pcm: &[i16], position: i64);
    /// The next `out.len()` samples, int16 scale; never fails (concealment or silence).
    fn pull(&self, out: &mut [f32]);
}

impl JitterBuffer for wair_core::jitter::Jitter {
    fn reset(&self) { wair_core::jitter::Jitter::reset(self) }
    fn push(&self, pcm: &[i16], position: i64) { wair_core::jitter::Jitter::push(self, pcm, position) }
    fn pull(&self, out: &mut [f32]) { wair_core::jitter::Jitter::pull(self, out) }
}

/// The direct feed: the jitter buffer, fed while the engine's direct source is open.
pub(super) struct Direct {
    jitter: Box<dyn JitterBuffer>,
    open: AtomicBool,
}

impl Direct {
    pub fn new(jitter: Box<dyn JitterBuffer>) -> Self { Self { jitter, open: AtomicBool::new(false) } }

    /// The engine opened its direct source: empty the jitter buffer and feed it from now on.
    pub fn open(&self) {
        self.jitter.reset();
        self.open.store(true, Ordering::SeqCst);
    }

    pub fn close(&self) { self.open.store(false, Ordering::SeqCst); }

    /// Mic thread: one written block.
    pub fn push(&self, pcm: &[i16], position: i64) {
        if self.open.load(Ordering::SeqCst) {
            self.jitter.push(pcm, position);
        }
    }

    /// Engine thread.
    pub fn pull(&self, out: &mut [f32]) {
        if self.open.load(Ordering::SeqCst) {
            self.jitter.pull(out);
        } else {
            out.fill(0.0);
        }
    }
}
