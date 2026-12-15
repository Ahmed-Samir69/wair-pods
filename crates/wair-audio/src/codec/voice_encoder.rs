//! HD voice downlink encoding (`VoiceEncoder.cs`).

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use libloading::Library;

use super::aac_decoder::FfmpegEncoder;
use super::ffmpeg::symbol;
use super::lc3::{Lc3Encoder, NATIVE_DLL};
use super::voice_decoder::{
    CODEC_CVSD, CODEC_LC3, CODEC_LC3_SPREAD, CODEC_MSBC, CVSD_RATE, LC3_FRAME_BYTES, LC3_FRAME_SAMPLES, LC3_FRAME_US, LC3_RATE, MSBC_FRAME_BYTES,
    MSBC_PACKET_BYTES, MSBC_RATE, OUTPUT_RATE, UNIT_HEADER, VoiceLink,
};

const RATE: i64 = OUTPUT_RATE as i64;
/// Every codec takes 7.5 ms frames: one LC3 frame, one mSBC frame (120 samples at 16 kHz), 60 CVSD
/// samples.
const FRAME_SAMPLES: usize = LC3_FRAME_SAMPLES;
const MSBC_FRAME_SAMPLES: usize = 120;
/// Link interval slots are 0.625 ms.
const SAMPLES_PER_SLOT: usize = (RATE * 625 / 1_000_000) as usize;
const PCM_CAPACITY: usize = 4096;
const UNIT_CAPACITY: usize = 512;
/// No audio for this long is a gap (Windows plays nothing there): the service's silence covers it
/// and the next audio starts anew.
const READ_TIMEOUT_MS: u32 = 50;
const OPEN_RETRY_MS: u64 = 1000;
const REOPEN_MS: u64 = 100;
/// Frames per 0xF2 message.
const MAX_BATCH_FRAMES: usize = 3;
/// Writes in flight beyond which frames are dropped (the pipe is stuck).
const MAX_PENDING_WRITES: usize = 4;
/// Drift: the average of (sent - link samples) over a window against the first window's. A frame
/// off drops or repeats one; more than RESYNC_SAMPLES is a jump (uplink lost or stalled), taken as
/// the new reference.
const DRIFT_WINDOW_FRAMES: usize = 2 * RATE as usize / FRAME_SAMPLES;
const RESYNC_SAMPLES: f64 = (RATE * 80 / 1000) as f64;

const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];
/// The 0xF2 message kind (`wair_ipc::aap::VOICE_DOWNLINK`).
const VOICE_DOWNLINK: u8 = 0xF2;

/// Where the downlink's 0xF2 messages go: the AAP session.
pub trait VoiceSink: Send + Sync + 'static {
    /// Writes one 0xF2 message's payload; false when the write failed.
    fn write_downlink(&self, data: &[u8]) -> bool;

    /// The session ended: frames are no longer written.
    fn closed(&self) -> bool {
        false
    }
}

impl VoiceSink for wair_core::session::Session {
    fn write_downlink(&self, data: &[u8]) -> bool {
        self.write_voice(VOICE_DOWNLINK, data)
    }
}

/// A loopback capture of what Windows plays to the attached pair, mono float 48 kHz.
pub trait Loopback: Send {
    /// Samples per capture packet.
    fn period(&self) -> u32;

    /// Waits up to `timeout_ms` for audio when none is buffered; returns the samples written to
    /// `out` (0 = none came, as while Windows plays nothing there), or a negative HRESULT when the
    /// stream failed (it is then dropped and opened again).
    fn read(&mut self, out: &mut [f32], timeout_ms: u32) -> i32;
}

/// Opens the downlink's capture; a negative HRESULT when it cannot (retried every second).
pub type OpenLoopback = Box<dyn FnMut() -> Result<Box<dyn Loopback>, i32> + Send>;

type LoopbackOpen = unsafe extern "system" fn(u64, *mut *mut c_void, *mut u32) -> i32;
type LoopbackRead = unsafe extern "system" fn(*mut c_void, *mut f32, u32, u32) -> i32;
type LoopbackClose = unsafe extern "system" fn(*mut c_void);

struct LoopbackApi {
    open: LoopbackOpen,
    read: LoopbackRead,
    close: LoopbackClose,
    _library: Library,
}

static LOOPBACK_API: Mutex<Option<&'static LoopbackApi>> = Mutex::new(None);

/// The `wpn_loopback_*` capture of wpods_native.dll (mixer.cpp) for the paired device with this
/// Bluetooth address (its A2DP output, else its Hands-Free one), loaded from `dir` or (None) the
/// standard DLL search. An error when the DLL is missing.
pub fn native_loopback(dir: Option<&Path>, address: u64) -> Result<OpenLoopback, String> {
    let api = {
        let mut loaded = LOOPBACK_API.lock().unwrap_or_else(|e| e.into_inner());
        match *loaded {
            Some(api) => api,
            None => {
                let path = dir.map_or_else(|| NATIVE_DLL.into(), |d| d.join(NATIVE_DLL));
                // SAFETY: wpods_native's DllMain does nothing that could conflict with this process.
                let library = unsafe { Library::new(&path) }.map_err(|e| format!("{NATIVE_DLL} not loaded: {e}"))?;
                let api = LoopbackApi {
                    open: symbol!(library, wpn_loopback_open),
                    read: symbol!(library, wpn_loopback_read),
                    close: symbol!(library, wpn_loopback_close),
                    _library: library,
                };
                let api: &'static LoopbackApi = Box::leak(Box::new(api));
                *loaded = Some(api);
                api
            }
        }
    };
    Ok(Box::new(move || {
        let mut capture = std::ptr::null_mut();
        let mut period = 0;
        // SAFETY: out-pointers to locals.
        let hr = unsafe { (api.open)(address, &mut capture, &mut period) };
        if hr < 0 {
            return Err(hr);
        }
        Ok(Box::new(NativeLoopback { api, capture, period }) as Box<dyn Loopback>)
    }))
}

struct NativeLoopback {
    api: &'static LoopbackApi,
    capture: *mut c_void,
    period: u32,
}

// SAFETY: a capture is used by one thread at a time, as wpn_loopback_read requires.
unsafe impl Send for NativeLoopback {}

impl Loopback for NativeLoopback {
    fn period(&self) -> u32 {
        self.period
    }

    fn read(&mut self, out: &mut [f32], timeout_ms: u32) -> i32 {
        // SAFETY: an open capture; the capacity is `out`'s length.
        unsafe { (self.api.read)(self.capture, out.as_mut_ptr(), out.len() as u32, timeout_ms) }
    }
}

impl Drop for NativeLoopback {
    fn drop(&mut self) {
        // SAFETY: opened by wpn_loopback_open, closed once.
        unsafe { (self.api.close)(self.capture) };
    }
}

enum Codec {
    Lc3(Lc3Encoder),
    Msbc(FfmpegEncoder),
    Cvsd(FfmpegEncoder),
}

/// State shared by the mic thread, the downlink thread and the writer.
struct Shared {
    stopping: AtomicBool,
    /// Uplink samples decoded since the link came up (mic thread adds, downlink thread reads).
    link_samples: AtomicI64,
    pending_writes: AtomicUsize,
    failed_writes: AtomicI64,
}

/// HD voice downlink of one voice link: what Windows plays to the attached pair (loopback, mono
/// 48 kHz) encoded in the link's codec and framing and sent as 0xF2 as it is captured, on its own
/// audio thread. The uplink's decoded samples ([`Self::advance_link`]) are the link's clock: when
/// the capture drifts a frame away from it, a frame is dropped or repeated. Created and dropped on
/// the mic thread.
pub struct VoiceEncoder {
    link: VoiceLink,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Stats>>,
}

impl VoiceEncoder {
    /// None for a codec this app cannot encode (its downlink stays the silent unit); an error when
    /// the native encoder cannot load.
    pub fn start(link: VoiceLink, sink: Arc<dyn VoiceSink>, open: OpenLoopback) -> Result<Option<Self>, String> {
        let codec = match link.codec {
            CODEC_LC3 | CODEC_LC3_SPREAD => Codec::Lc3(Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE)?),
            CODEC_MSBC => Codec::Msbc(FfmpegEncoder::new("sbc", &[("msbc", "1")], MSBC_RATE, MSBC_FRAME_SAMPLES)?),
            CODEC_CVSD => Codec::Cvsd(FfmpegEncoder::pcm(CVSD_RATE)?),
            _ => {
                log::info!(target: "voice", "codec {}: no encoder, the downlink stays silent", link.codec);
                return Ok(None);
            }
        };
        let shared = Arc::new(Shared {
            stopping: AtomicBool::new(false),
            link_samples: AtomicI64::new(0),
            pending_writes: AtomicUsize::new(0),
            failed_writes: AtomicI64::new(0),
        });
        let writer = spawn_writer(sink.clone(), shared.clone()).map_err(|e| e.to_string())?;
        let mut downlink = Downlink::new(link, codec, sink, writer, shared.clone(), open);
        let thread = thread::Builder::new().name("voice downlink".into()).spawn(move || downlink.run()).map_err(|e| e.to_string())?;
        Ok(Some(Self { link, shared, thread: Some(thread) }))
    }

    /// Mic thread: `samples` uplink samples (48 kHz) were decoded or concealed.
    pub fn advance_link(&self, samples: usize) {
        self.shared.link_samples.fetch_add(samples as i64, Ordering::SeqCst);
    }
}

impl Drop for VoiceEncoder {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        let Some(thread) = self.thread.take() else {
            return;
        };
        thread.thread().unpark();
        let s = thread.join().unwrap_or_default();
        log::info!(
            target: "voice",
            "codec {} downlink ended: {} frames sent ({} silent lead-in), {} dropped and {} repeated for drift, {} resyncs, {} capture gaps, {} not written (pipe stuck or session closed), {} writes failed, {} encode errors",
            self.link.codec,
            s.frames - s.stuck_dropped,
            s.lead_in,
            s.dropped,
            s.repeated,
            s.resyncs,
            s.gaps,
            s.stuck_dropped,
            self.shared.failed_writes.load(Ordering::SeqCst),
            s.encode_errors
        );
    }
}

/// The writes run on their own thread, so a slow pipe never holds up the capture (the C# writes
/// asynchronously); it ends once the downlink thread is gone and its queue is written.
fn spawn_writer(sink: Arc<dyn VoiceSink>, shared: Arc<Shared>) -> std::io::Result<Sender<Vec<u8>>> {
    let (tx, rx) = channel::<Vec<u8>>();
    thread::Builder::new().name("voice downlink write".into()).spawn(move || {
        for message in rx {
            if !sink.write_downlink(&message) {
                shared.failed_writes.fetch_add(1, Ordering::SeqCst);
            }
            shared.pending_writes.fetch_sub(1, Ordering::SeqCst);
        }
    })?;
    Ok(tx)
}

#[derive(Default)]
struct Stats {
    frames: i64,
    lead_in: i64,
    dropped: i64,
    repeated: i64,
    resyncs: i64,
    gaps: i64,
    stuck_dropped: i64,
    encode_errors: i64,
}

/// The downlink thread's state.
struct Downlink {
    link: VoiceLink,
    codec: Codec,
    sink: Arc<dyn VoiceSink>,
    writer: Sender<Vec<u8>>,
    shared: Arc<Shared>,
    open: OpenLoopback,
    capture: Option<Box<dyn Loopback>>,
    period: usize,
    open_error: i32,
    pcm: Box<[f32; PCM_CAPACITY]>,
    fill: usize,
    unit: [u8; UNIT_CAPACITY],
    batch: Box<[u8; MAX_BATCH_FRAMES * UNIT_CAPACITY]>,
    batch_bytes: usize,
    batch_frames: usize,
    sequence: u8,
    // Since the last start (first audio, or audio after a gap): link samples then, samples sent
    // since, drift window.
    anchored: bool,
    anchor_link: i64,
    sent: i64,
    window_sum: f64,
    window_frames: usize,
    reference: Option<f64>,
    drop: bool,
    repeat: bool,
    stats: Stats,
}

impl Downlink {
    fn new(link: VoiceLink, codec: Codec, sink: Arc<dyn VoiceSink>, writer: Sender<Vec<u8>>, shared: Arc<Shared>, open: OpenLoopback) -> Self {
        Self {
            link,
            codec,
            sink,
            writer,
            shared,
            open,
            capture: None,
            period: 0,
            open_error: 0,
            pcm: Box::new([0.0; PCM_CAPACITY]),
            fill: 0,
            unit: [0; UNIT_CAPACITY],
            batch: Box::new([0; MAX_BATCH_FRAMES * UNIT_CAPACITY]),
            batch_bytes: 0,
            batch_frames: 0,
            sequence: 0,
            anchored: false,
            anchor_link: 0,
            sent: 0,
            window_sum: 0.0,
            window_frames: 0,
            reference: None,
            drop: false,
            repeat: false,
            stats: Stats::default(),
        }
    }

    fn stopping(&self) -> bool {
        self.shared.stopping.load(Ordering::SeqCst)
    }

    fn run(&mut self) -> Stats {
        make_audio_thread();
        while !self.stopping() {
            if self.capture.is_none() && !self.open() {
                thread::park_timeout(Duration::from_millis(OPEN_RETRY_MS));
                continue;
            }
            let capture = self.capture.as_mut().expect("open capture");
            let read = capture.read(&mut self.pcm[self.fill..], READ_TIMEOUT_MS);
            if read < 0 {
                log::warn!(target: "voice", "downlink capture failed: 0x{read:08X}, reopening");
                self.capture = None;
                self.restart();
                thread::park_timeout(Duration::from_millis(REOPEN_MS));
                continue;
            }
            if read == 0 {
                if self.anchored {
                    self.stats.gaps += 1;
                    self.restart();
                }
                continue;
            }
            self.fill += read as usize;
            let mut offset = 0;
            while self.fill - offset >= FRAME_SAMPLES {
                self.frame(offset);
                offset += FRAME_SAMPLES;
            }
            self.pcm.copy_within(offset..self.fill, 0);
            self.fill -= offset;
            self.flush();
        }
        self.capture = None;
        std::mem::take(&mut self.stats)
    }

    fn open(&mut self) -> bool {
        match (self.open)() {
            Ok(capture) => {
                self.open_error = 0;
                self.period = capture.period() as usize;
                log::info!(target: "voice", "downlink capture opened: {} samples per packet", self.period);
                self.capture = Some(capture);
                true
            }
            Err(hr) => {
                if hr != self.open_error {
                    self.open_error = hr;
                    log::warn!(target: "voice", "downlink capture not opened: 0x{hr:08X}, retrying every {OPEN_RETRY_MS} ms");
                }
                false
            }
        }
    }

    /// A gap or a reopen: the partial frame is dropped and the next audio starts anew.
    fn restart(&mut self) {
        self.anchored = false;
        self.fill = 0;
    }

    /// The frame at `offset` of the capture buffer.
    fn frame(&mut self, offset: usize) {
        if !self.anchored {
            self.anchor();
        }
        if self.drop {
            self.drop = false;
            self.stats.dropped += 1;
        } else {
            let frame = &mut self.pcm[offset..offset + FRAME_SAMPLES];
            frame.iter_mut().for_each(|s| *s = s.clamp(-1.0, 1.0));
            self.encode(Some(offset));
            if self.repeat {
                self.repeat = false;
                self.stats.repeated += 1;
                self.encode(Some(offset));
            }
        }
        self.track_drift();
    }

    /// The service's queue ran dry meanwhile: silence goes first, enough to cover a link interval
    /// plus a capture packet, so the packets' arrival pattern does not run it dry again.
    fn anchor(&mut self) {
        self.anchored = true;
        self.anchor_link = self.shared.link_samples.load(Ordering::SeqCst);
        self.sent = 0;
        self.window_sum = 0.0;
        self.window_frames = 0;
        self.reference = None;
        self.drop = false;
        self.repeat = false;
        let lead_in = (usize::from(self.link.interval) * SAMPLES_PER_SLOT + self.period).div_ceil(FRAME_SAMPLES);
        for _ in 0..lead_in {
            self.encode(None);
            self.stats.lead_in += 1;
        }
    }

    /// Window averages smooth out the uplink's and capture's arrival in bursts.
    fn track_drift(&mut self) {
        self.window_sum += (self.sent - (self.shared.link_samples.load(Ordering::SeqCst) - self.anchor_link)) as f64;
        self.window_frames += 1;
        if self.window_frames < DRIFT_WINDOW_FRAMES {
            return;
        }
        let average = self.window_sum / self.window_frames as f64;
        self.window_sum = 0.0;
        self.window_frames = 0;
        let Some(reference) = self.reference else {
            self.reference = Some(average);
            return;
        };
        let drift = average - reference;
        if drift.abs() > RESYNC_SAMPLES {
            self.reference = Some(average);
            self.stats.resyncs += 1;
        } else if drift > FRAME_SAMPLES as f64 {
            self.drop = true;
        } else if drift < -(FRAME_SAMPLES as f64) {
            self.repeat = true;
        }
    }

    /// One frame (the capture buffer's at `offset`, None for silence) into the batch in the link's
    /// framing; the service rewrites the sequence bytes.
    fn encode(&mut self, offset: Option<usize>) {
        static SILENCE: [f32; FRAME_SAMPLES] = [0.0; FRAME_SAMPLES];
        let frame = match offset {
            Some(o) => &self.pcm[o..o + FRAME_SAMPLES],
            None => &SILENCE[..],
        };
        let length = match &mut self.codec {
            Codec::Lc3(lc3) => {
                self.unit[0] = self.sequence;
                self.sequence = self.sequence.wrapping_add(1);
                self.unit[1] = LC3_FRAME_BYTES as u8;
                if lc3.encode(frame, &mut self.unit[UNIT_HEADER..UNIT_HEADER + LC3_FRAME_BYTES]) { (UNIT_HEADER + LC3_FRAME_BYTES) as i32 } else { -1 }
            }
            Codec::Msbc(ffmpeg) => encode_msbc(ffmpeg, frame, &mut self.unit, &mut self.sequence),
            Codec::Cvsd(ffmpeg) => {
                if ffmpeg.push(frame) {
                    ffmpeg.next(&mut self.unit)
                } else {
                    -1
                }
            }
        };
        if length < 0 {
            self.stats.encode_errors += 1;
            return;
        }
        let length = length as usize;
        if self.batch_bytes + length > self.batch.len() {
            self.flush();
        }
        self.batch[self.batch_bytes..self.batch_bytes + length].copy_from_slice(&self.unit[..length]);
        self.batch_bytes += length;
        self.batch_frames += 1;
        self.sent += FRAME_SAMPLES as i64;
        self.stats.frames += 1;
        if self.batch_frames >= MAX_BATCH_FRAMES {
            self.flush();
        }
    }

    /// Sends the batch as one 0xF2 message. Frames that cannot be written (session closed, pipe
    /// stuck) are not counted as sent, so the drift reference stays right.
    fn flush(&mut self) {
        if self.batch_frames == 0 {
            return;
        }
        let frames = self.batch_frames as i64;
        let bytes = self.batch_bytes;
        self.batch_bytes = 0;
        self.batch_frames = 0;
        if bytes == 0 {
            return;
        }
        if self.sink.closed() || self.shared.pending_writes.load(Ordering::SeqCst) >= MAX_PENDING_WRITES {
            self.stats.stuck_dropped += frames;
            self.sent -= frames * FRAME_SAMPLES as i64;
            return;
        }
        self.shared.pending_writes.fetch_add(1, Ordering::SeqCst);
        if self.writer.send(self.batch[..bytes].to_vec()).is_err() {
            self.shared.pending_writes.fetch_sub(1, Ordering::SeqCst);
            self.shared.failed_writes.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// 0, 1 or (resampler timing) 2 packets of H2 header + 57-byte frame + pad byte.
fn encode_msbc(ffmpeg: &mut FfmpegEncoder, frame: &[f32], unit: &mut [u8; UNIT_CAPACITY], sequence: &mut u8) -> i32 {
    if !ffmpeg.push(frame) {
        return -1;
    }
    let mut length = 0;
    while length + MSBC_PACKET_BYTES <= unit.len() {
        let encoded = ffmpeg.next(&mut unit[length + UNIT_HEADER..length + UNIT_HEADER + MSBC_FRAME_BYTES]);
        if encoded == 0 {
            break;
        }
        if encoded != MSBC_FRAME_BYTES as i32 {
            return -1;
        }
        unit[length] = 0x01;
        unit[length + 1] = H2_SEQUENCE[usize::from(*sequence & 3)];
        *sequence = sequence.wrapping_add(1);
        unit[length + MSBC_PACKET_BYTES - 1] = 0;
        length += MSBC_PACKET_BYTES;
    }
    length as i32
}

/// Makes the calling thread a real-time audio thread for its lifetime: MMCSS "Pro Audio" priority
/// and no power throttling; and flushes denormals to zero (FTZ/DAZ). The C# also pins it to
/// performance cores, which is left to the shared thread helper.
fn make_audio_thread() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            AvSetMmThreadCharacteristicsW, GetCurrentThread, SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
            THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE, ThreadPowerThrottling,
        };
        use windows::core::w;
        let mut task_index = 0u32;
        // SAFETY: plain Win32 calls on the current thread.
        unsafe {
            if let Err(e) = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) {
                log::warn!(target: "native", "MMCSS Pro Audio not set: {e}");
            }
            // ControlMask EXECUTION_SPEED with StateMask 0 = never throttled (HighQoS).
            let state = THREAD_POWER_THROTTLING_STATE {
                Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: 0,
            };
            if let Err(e) = SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&raw const state).cast(),
                size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            ) {
                log::warn!(target: "native", "thread power throttling not disabled: {e}");
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::aac_decoder::tests::{sine, tone};
    use crate::codec::ffmpeg::{self as ff, test_dir};
    use crate::codec::lc3;
    use crate::codec::voice_decoder::{MAX_UNIT_SAMPLES, VoiceDecoder};
    use std::time::Instant;

    #[derive(Default)]
    struct Collect(Mutex<Vec<Vec<u8>>>);

    impl VoiceSink for Collect {
        fn write_downlink(&self, data: &[u8]) -> bool {
            self.0.lock().unwrap().push(data.to_vec());
            true
        }
    }

    /// A capture playing a 1 kHz tone in 480-sample packets, 10 ms apart, for `packets` packets.
    struct Tone {
        position: usize,
        packets: usize,
    }

    impl Loopback for Tone {
        fn period(&self) -> u32 {
            480
        }

        fn read(&mut self, out: &mut [f32], timeout_ms: u32) -> i32 {
            if self.packets == 0 {
                thread::sleep(Duration::from_millis(u64::from(timeout_ms)));
                return 0;
            }
            thread::sleep(Duration::from_millis(10));
            let n = out.len().min(480);
            out[..n].copy_from_slice(&sine(1000.0, 0.3, self.position, n));
            self.position += n;
            self.packets -= 1;
            n as i32
        }
    }

    fn tone_capture(packets: usize) -> OpenLoopback {
        let mut opened = false;
        Box::new(move || {
            // The first open fails, as when the pair has no active output yet.
            if !opened {
                opened = true;
                return Err(0x8007_0490u32 as i32);
            }
            Ok(Box::new(Tone { position: 0, packets }) as Box<dyn Loopback>)
        })
    }

    fn run(link: VoiceLink, packets: usize) -> Vec<u8> {
        let sink = Arc::new(Collect::default());
        let encoder = VoiceEncoder::start(link, sink.clone(), tone_capture(packets)).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // The link's clock advances with the capture: 360 samples per 7.5 ms.
        while Instant::now() < deadline && sink.0.lock().unwrap().iter().map(Vec::len).sum::<usize>() < packets * 4 * 60 / 3 {
            encoder.advance_link(360);
            thread::sleep(Duration::from_millis(7));
        }
        drop(encoder);
        thread::sleep(Duration::from_millis(50));
        sink.0.lock().unwrap().concat()
    }

    fn decode(link: VoiceLink, data: &[u8]) -> Vec<f32> {
        let mut d = VoiceDecoder::create(link).unwrap().unwrap();
        d.push(data);
        let mut out = vec![0f32; MAX_UNIT_SAMPLES];
        let mut pcm = Vec::new();
        loop {
            let n = d.next(&mut out);
            if n == 0 {
                return pcm;
            }
            pcm.extend_from_slice(&out[..n]);
        }
    }

    #[test]
    fn unknown_codecs_have_no_encoder() {
        let link = VoiceLink { codec: 3, interval: 12, packet_in: 60, packet_out: 60 };
        let open: OpenLoopback = Box::new(|| Err(-1));
        assert!(VoiceEncoder::start(link, Arc::new(Collect::default()), open).unwrap().is_none());
    }

    #[test]
    #[ignore = "needs wpods_native.dll of the C# build"]
    fn lc3_downlink_carries_the_capture() {
        lc3::load(Some(&test_dir())).unwrap();
        let link = VoiceLink { codec: CODEC_LC3, interval: 12, packet_in: 60, packet_out: 60 };
        let data = run(link, 100);
        assert!(data.len() >= 60 * 100, "{}", data.len());
        assert_eq!(data.len() % 60, 0);
        assert!(data.chunks(60).all(|u| u[1] == 58));
        let pcm = decode(link, &data);
        // Lead-in silence first ((12 * 30 + 480 + 359) / 360 = 3 frames), then the tone.
        assert!(pcm[..360].iter().all(|s| s.abs() < 0.01));
        let (share, _) = tone(&pcm[360 * 10..360 * 100], 1000.0);
        assert!(share > 0.95, "{share}");
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn msbc_downlink_carries_the_capture() {
        ff::load(Some(&test_dir())).unwrap();
        let link = VoiceLink { codec: CODEC_MSBC, interval: 12, packet_in: 60, packet_out: 60 };
        let data = run(link, 100);
        assert_eq!(data.len() % MSBC_PACKET_BYTES, 0);
        assert!(data.chunks(MSBC_PACKET_BYTES).all(|p| p[0] == 0x01 && p[2] == 0xAD));
        let pcm = decode(link, &data);
        assert!(pcm.len() >= 360 * 90, "{}", pcm.len());
        let (share, _) = tone(&pcm[360 * 10..360 * 90], 1000.0);
        assert!(share > 0.9, "{share}");
    }
}
