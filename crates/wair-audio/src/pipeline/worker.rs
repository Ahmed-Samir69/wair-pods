//! The mic thread (`MicPipeline.RunMicThread` and what it calls): decodes the queued packets, runs
//! the stages on 480-sample frames and writes the virtual mic.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use wair_ipc::aap::{VoiceLink as IpcVoiceLink, VoiceLinkState};

use super::packet::{LevelMeter, Timeline, records};
use super::slot::Active;
use super::{
    Downlink, FRAME_BUDGET, Inner, LEVEL_LOG_INTERVAL_MS, MAKE_UP_GAIN, MAX_CONSECUTIVE_ERRORS, MicSlot, PCM_CAPACITY,
    SessionSink, TIMING_LOG_INTERVAL_MS, Uplink, lock,
};
use super::AuDecoder;
use crate::codec::voice_decoder::{OUTPUT_RATE, VoiceLink};
use crate::enhance::soft_limiter::to_pcm16;
use crate::stage::FRAME;

/// A 0x58 packet or 0x05 voice data (pooled, received at `tick`), a voice link report, or a
/// detach reset.
pub(super) enum Work {
    Reset(mpsc::Sender<()>),
    StereoMic { data: Vec<u8>, tick: i64 },
    VoiceLink { link: IpcVoiceLink, tick: i64 },
    Voice { data: Vec<u8>, tick: i64 },
}

impl Work {
    fn tick(&self) -> i64 {
        match self {
            Self::Reset(_) => 0,
            Self::StereoMic { tick, .. } | Self::VoiceLink { tick, .. } | Self::Voice { tick, .. } => *tick,
        }
    }

    fn has_data(&self) -> bool { matches!(self, Self::StereoMic { .. } | Self::Voice { .. }) }

    fn into_data(self) -> Option<Vec<u8>> {
        match self {
            Self::StereoMic { data, .. } | Self::Voice { data, .. } => Some(data),
            _ => None,
        }
    }
}

/// Packets from the read loop to the mic thread.
#[derive(Default)]
pub(super) struct WorkQueue {
    pub items: VecDeque<Work>,
    /// Packet buffers for reuse, so the mic thread frees nothing.
    pub pool: Vec<Vec<u8>>,
    pub dropped: u32,
    pub stop: bool,
}

const POOL_LIMIT: usize = 64;

impl WorkQueue {
    /// Behind real time: drops the oldest audio rather than play it ever later.
    pub fn push(&mut self, work: Work, max_backlog_ms: i64) {
        let tick = work.tick();
        self.items.push_back(work);
        while self.items.front().is_some_and(|w| w.has_data() && tick - w.tick() > max_backlog_ms) {
            if let Some(data) = self.items.pop_front().and_then(Work::into_data) {
                self.recycle(data);
            }
            self.dropped += 1;
        }
    }

    pub fn recycle(&mut self, data: Vec<u8>) {
        if self.pool.len() < POOL_LIMIT {
            self.pool.push(data);
        }
    }
}

/// Mic-thread state.
pub(super) struct MicThread {
    pub pcm: Box<[f32]>,
    output: Box<[i16]>,
    pub decoder: Option<Box<dyn AuDecoder>>,
    /// HD voice: the current voice link's decoder, None while the link is down or its codec is not
    /// decoded; and its downlink, None while the link is down or its codec has no encoder.
    voice: Option<Box<dyn Uplink>>,
    downlink: Option<Box<dyn Downlink>>,
    pub fill: usize,
    pub timeline: Timeline,
    errors: u32,
    input_meter: LevelMeter,
    output_meter: LevelMeter,
    level_log_tick: i64,
    timing_log_tick: i64,
    last_decoder_flush_log: i64,
    /// Frames whose stages took longer than their 10 ms of audio, since the last timing check.
    frames: u32,
    late_frames: u32,
    slowest_frame: Duration,
    pub model: Active,
    pub enhancement: Active,
}

impl MicThread {
    pub fn new() -> Self {
        Self {
            pcm: vec![0.0; PCM_CAPACITY].into_boxed_slice(),
            output: vec![0; PCM_CAPACITY].into_boxed_slice(),
            decoder: None,
            voice: None,
            downlink: None,
            fill: 0,
            timeline: Timeline::default(),
            errors: 0,
            input_meter: LevelMeter::default(),
            output_meter: LevelMeter::default(),
            level_log_tick: 0,
            timing_log_tick: 0,
            last_decoder_flush_log: i64::MIN / 2,
            frames: 0,
            late_frames: 0,
            slowest_frame: Duration::ZERO,
            model: Active::default(),
            enhancement: Active::default(),
        }
    }

    fn active(&mut self, slot: MicSlot) -> &mut Active {
        match slot {
            MicSlot::Mode => &mut self.model,
            MicSlot::Enhancement => &mut self.enhancement,
        }
    }

    fn reset_stream(&mut self, inner: &Inner, now: i64) {
        inner.flush.store(false, Ordering::SeqCst);
        self.fill = 0;
        self.errors = 0;
        self.input_meter = LevelMeter::default();
        self.output_meter = LevelMeter::default();
        self.level_log_tick = now;
        self.timing_log_tick = now;
    }

    /// One 0x58 audio packet, received at tick `now`.
    fn process_packet(&mut self, inner: &Inner, packet: &[u8], now: i64) {
        if inner.flush.load(Ordering::SeqCst) {
            self.reset_stream(inner, now);
            if let Some(d) = self.decoder.as_mut() {
                d.flush();
            }
            self.timeline.position = -1;
        }
        if self.decoder.is_none() && !self.try_create_native(inner) {
            return;
        }
        let mut audio = false;
        // Records: u32 timestamp, u8 length L, L bytes AU. A malformed record ends the packet.
        for (timestamp, au) in records(packet) {
            self.timeline.track(timestamp);
            audio |= self.decode(inner, au, now);
        }
        if audio {
            inner.on_decoded(now, false);
        }
    }

    fn try_create_native(&mut self, inner: &Inner) -> bool {
        if inner.lock().native_failed {
            return false;
        }
        match (inner.deps.stereo_mic)() {
            Ok(decoder) => {
                log::info!(target: "mic", "decoder created");
                self.decoder = Some(decoder);
                true
            }
            Err(e) => {
                // Problem (M1) until the next session, which retries.
                log::error!(target: "mic", "decoder init failed: {e}");
                let mut st = inner.lock();
                st.native_failed = true;
                inner.update_status_locked(&mut st, "decoder init failed");
                false
            }
        }
    }

    /// A failed AU is skipped (counted as lost, so the position moves past it); repeated failures
    /// flush the decoder.
    fn decode(&mut self, inner: &Inner, au: &[u8], now: i64) -> bool {
        let Some(decoder) = self.decoder.as_mut() else { return false };
        let fill = self.fill;
        let samples = decoder.decode(au, &mut self.pcm[fill..]);
        if samples < 0 {
            self.timeline.reject();
            self.errors += 1;
            if self.errors >= MAX_CONSECUTIVE_ERRORS {
                decoder.flush();
                self.errors = 0;
                if now - self.last_decoder_flush_log >= 1000 {
                    self.last_decoder_flush_log = now;
                    log::warn!(target: "mic", "{MAX_CONSECUTIVE_ERRORS} AUs rejected in a row, decoder flushed");
                }
            }
            return false;
        }
        self.errors = 0;
        if samples == 0 {
            return false;
        }
        let samples = samples as usize;
        for &s in &self.pcm[fill..fill + samples] {
            self.input_meter.add(s);
        }
        self.fill += samples;
        self.emit(inner, now);
        true
    }

    /// A voice link that came up gets a new decoder and downlink; a link down drops them.
    fn apply_voice_link(&mut self, inner: &Inner, link: IpcVoiceLink) {
        let params = VoiceLink { codec: link.codec, interval: link.interval, packet_in: link.packet_in, packet_out: link.packet_out };
        if link.state == VoiceLinkState::Up && self.voice.as_ref().is_some_and(|v| v.link() == params) {
            return;
        }
        self.downlink = None;
        self.voice = None;
        if link.state != VoiceLinkState::Up {
            return;
        }
        match (inner.deps.voice)(params) {
            Ok(voice) => self.voice = voice,
            Err(e) => {
                // Problem (M1) while HD voice is on; its own flag, so the stereo mic's decoder is
                // still tried without it.
                log::error!(target: "mic", "voice decoder init failed: {e}");
                let mut st = inner.lock();
                st.voice_native_failed = true;
                inner.update_status_locked(&mut st, "voice decoder init failed");
                return;
            }
        }
        {
            let mut st = inner.lock();
            if st.voice_native_failed {
                st.voice_native_failed = false;
                inner.update_status_locked(&mut st, "voice decoder created");
            }
        }
        self.fill = 0;
        // Positions start at this PC's clock: a new link continues the old one's timeline, so the
        // service's jitter buffer never takes its samples as late.
        self.timeline.position = inner.now() * i64::from(OUTPUT_RATE / 1000);
        if let Some(silence) = self.voice.as_mut().and_then(|v| v.take_silence()) {
            inner.send_downlink(silence);
        }
        self.start_downlink(inner, params);
    }

    /// After the silent unit went out: the service sends that until the downlink's first data
    /// comes.
    fn start_downlink(&mut self, inner: &Inner, link: VoiceLink) {
        let session = inner.lock().session.clone();
        let (Some(_), Some(session)) = (&self.voice, session) else { return };
        let open = inner.host.open_loopback(session.address());
        match (inner.deps.downlink)(link, Arc::new(SessionSink(session)), open) {
            Ok(downlink) => self.downlink = downlink,
            // The uplink still works; the downlink stays the silent unit.
            Err(e) => log::error!(target: "mic", "voice encoder init failed: {e}"),
        }
    }

    /// One 0x05 message; samples are dropped (but counted) while nobody listens.
    fn process_voice(&mut self, inner: &Inner, data: &[u8], now: i64) {
        if self.voice.is_none() {
            return;
        }
        if inner.flush.load(Ordering::SeqCst) {
            self.reset_stream(inner, now);
        }
        let mut audio = false;
        if let Some(voice) = self.voice.as_mut() {
            voice.push(data);
        }
        loop {
            let fill = self.fill;
            let Some(voice) = self.voice.as_mut() else { break };
            let samples = voice.next(&mut self.pcm[fill..]);
            if samples == 0 {
                break;
            }
            audio = true;
            if let Some(downlink) = &self.downlink {
                downlink.advance_link(samples);
            }
            if !inner.capturing.load(Ordering::SeqCst) {
                self.timeline.position += samples as i64;
                continue;
            }
            for &s in &self.pcm[fill..fill + samples] {
                self.input_meter.add(s);
            }
            self.fill += samples;
            self.emit(inner, now);
        }
        if let Some(silence) = self.voice.as_mut().and_then(|v| v.take_silence()) {
            inner.send_downlink(silence);
        }
        if audio {
            inner.on_decoded(now, true);
        }
    }

    /// Without stages everything is written at once; otherwise whole 480-sample frames are written.
    pub fn emit(&mut self, inner: &Inner, now: i64) {
        let model = self.model.take_swap(inner.pending(MicSlot::Mode), MicSlot::Mode);
        let enhancement = self.enhancement.take_swap(inner.pending(MicSlot::Enhancement), MicSlot::Enhancement);
        let mut ready = 0;
        if !model && !enhancement {
            ready = self.fill;
            apply_gain(&mut self.pcm[..ready]);
        } else {
            while self.fill - ready >= FRAME {
                let start = Instant::now();
                self.run_stage(inner, MicSlot::Mode, ready);
                apply_gain(&mut self.pcm[ready..ready + FRAME]);
                self.run_stage(inner, MicSlot::Enhancement, ready);
                let took = start.elapsed();
                self.frames += 1;
                if took > FRAME_BUDGET {
                    self.late_frames += 1;
                }
                self.slowest_frame = self.slowest_frame.max(took);
                ready += FRAME;
            }
            if ready == 0 {
                return;
            }
        }
        for i in 0..ready {
            let sample = to_pcm16(self.pcm[i]);
            self.output[i] = sample;
            self.output_meter.add(f32::from(sample) / 32768.0);
        }
        let position = self.timeline.position;
        inner.output.write(&self.output[..ready], position);
        inner.direct.push(&self.output[..ready], position);
        self.timeline.position += ready as i64;
        self.fill -= ready;
        self.pcm.copy_within(ready..ready + self.fill, 0);
        if now - self.level_log_tick >= LEVEL_LOG_INTERVAL_MS {
            self.level_log_tick = now;
            log::info!(
                target: "mic",
                "level in {} | out {} | model {}, enhancement {}, gain {MAKE_UP_GAIN:.2}",
                self.input_meter.take(),
                self.output_meter.take(),
                self.model.option.map_or("none", |o| o.id),
                self.enhancement.option.map_or("off", |o| o.id)
            );
        }
        if now - self.timing_log_tick >= TIMING_LOG_INTERVAL_MS {
            self.timing_log_tick = now;
            self.log_timing(inner);
        }
    }

    /// A stage that panics is dropped and the frame passes through as it is.
    fn run_stage(&mut self, inner: &Inner, slot: MicSlot, offset: usize) {
        let frame = &mut self.pcm[offset..offset + FRAME];
        let active = match slot {
            MicSlot::Mode => &mut self.model,
            MicSlot::Enhancement => &mut self.enhancement,
        };
        if let Err(id) = active.run(frame, slot) {
            let mut st = inner.lock();
            st.slot(slot).forget(id);
            inner.host.stage_stopped(st.address());
        }
    }

    /// Warns at most once a second when frames ran over their real time or queued audio had to be
    /// dropped.
    fn log_timing(&mut self, inner: &Inner) {
        let dropped = std::mem::take(&mut lock(&inner.queue).dropped);
        if self.late_frames > 0 || dropped > 0 {
            log::warn!(
                target: "mic",
                "behind real time: {} of {} frames over 10 ms (slowest {:.1} ms), {dropped} packets dropped",
                self.late_frames,
                self.frames,
                self.slowest_frame.as_secs_f64() * 1000.0
            );
        }
        self.frames = 0;
        self.late_frames = 0;
        self.slowest_frame = Duration::ZERO;
    }

    /// The detach's reset.
    fn reset(&mut self, inner: &Inner) {
        self.decoder = None;
        self.downlink = None;
        self.voice = None;
        self.fill = 0;
        self.timeline = Timeline::default();
        let mut st = inner.lock();
        st.native_failed = false;
        st.voice_native_failed = false;
        for slot in [MicSlot::Mode, MicSlot::Enhancement] {
            if let Some(id) = st.slot(slot).reset() {
                inner.report_locked(&mut st, slot, id, super::StageLoad::Failed, None);
            }
            super::slot::dispose_later(inner.pending(slot).clear());
            self.active(slot).reset();
        }
    }
}

fn apply_gain(samples: &mut [f32]) {
    for s in samples {
        *s *= MAKE_UP_GAIN;
    }
}

impl Inner {
    pub(super) fn run_mic_thread(&self) {
        make_audio_thread();
        loop {
            {
                let mut q = lock(&self.queue);
                while q.items.is_empty() {
                    if q.stop {
                        return;
                    }
                    q = self.queued.wait(q).unwrap_or_else(|e| e.into_inner());
                }
            }
            self.run_queue();
        }
    }

    /// Processes the queued work until the queue is empty.
    pub(super) fn run_queue(&self) {
        let mut mic = lock(&self.mic);
        loop {
            let Some(work) = lock(&self.queue).items.pop_front() else { return };
            let data = match work {
                Work::Reset(done) => {
                    mic.reset(self);
                    let _ = done.send(());
                    continue;
                }
                Work::StereoMic { data, tick } => {
                    guard(|| mic.process_packet(self, &data, tick));
                    Some(data)
                }
                Work::VoiceLink { link, .. } => {
                    guard(|| mic.apply_voice_link(self, link));
                    None
                }
                Work::Voice { data, tick } => {
                    guard(|| mic.process_voice(self, &data, tick));
                    Some(data)
                }
            };
            if let Some(data) = data {
                lock(&self.queue).recycle(data);
            }
        }
    }
}

/// Runs one item; a panic is logged and the thread goes on.
fn guard(f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        log::error!(target: "mic", "audio packet failed");
    }
}

/// Makes the mic thread a real-time audio thread: MMCSS "Pro Audio", no power throttling, the
/// performance cores; and flushes denormals to zero (subnormals in the models' states take the slow
/// path; this thread is the mic's alone, so FTZ/DAZ stays on).
fn make_audio_thread() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW;
        use windows::core::w;
        let mut task_index = 0u32;
        // SAFETY: plain Win32 call on the current thread; the task is kept for the thread's life.
        if let Err(e) = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) } {
            log::warn!(target: "native", "MMCSS Pro Audio not set: {e}");
        }
        crate::mixer::use_performance_cores();
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: sets the MXCSR flush-to-zero and denormals-are-zero bits of this thread.
    unsafe {
        let mut csr = 0u32;
        std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
        csr |= 0x8040;
        std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
    }
}
