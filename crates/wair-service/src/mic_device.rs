//! The wair-pods microphone (`MicDevice.cs`): a virtual USB Audio Class 1 capture device (mono
//! 48 kHz 16-bit) for Windows' usbaudio driver, named "<terminal> (<product>)" = "Headset (A2DP,
//! <AirPods name>)", or "Headset (HD, ...)" for a model without the stereo mic, whose mic is HD
//! voice. The serial comes from the pair's address, so each pair has its own endpoint.
//! SET_INTERFACE 1 alt 1/0 = an app started/stopped recording.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI16, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use wair_core::jitter::Jitter;
use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};

use crate::radio_driver;
use crate::registry::Key;
use crate::usbip::{self, CMD_SUBMIT, CMD_UNLINK, ECONNRESET, EPIPE, NO_ISO, u32_at};
use crate::winusb::{self, IsoResult};

pub(crate) const VID: u16 = 0x1209;
/// pid.codes shared test PID.
pub(crate) const PID: u16 = 0x0001;
const RATE: u32 = 48000;
/// Feature unit 2's volume range: -60..0 dB in 1/256 dB.
const MIN_VOLUME: i16 = -60 * 256;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

/// The shared jitter buffer (playout by the AirPods' clock, concealment). One for the service's
/// lifetime: a mic is made per attach, and only one is attached at a time.
fn shared_jitter() -> Arc<Jitter> {
    static JITTER: OnceLock<Arc<Jitter>> = OnceLock::new();
    JITTER.get_or_init(|| Arc::new(Jitter::new())).clone()
}

type CaptureChanged = Box<dyn Fn(bool) + Send + Sync>;

/// Configuration and alternate setting as Windows set them (URB loop thread only).
#[derive(Default)]
struct Setup {
    configuration: u8,
    alt: u8,
}

pub(crate) struct MicDevice {
    /// The USB product string: "A2DP, name" or "HD, name".
    pub(crate) product: String,
    pub(crate) serial: String,
    pub(crate) device: [u8; 18],
    pub(crate) config: Vec<u8>,
    strings: HashMap<u8, Vec<u8>>,
    jitter: Arc<Jitter>,
    capturing: AtomicBool,
    /// Peaks of `push` and `fill`, which run on different threads.
    peaks: Mutex<(i32, i32)>,
    /// Feature unit 2 as Windows set it: mute, and volume in 1/256 dB with its linear gain (f32 bits).
    muted: AtomicBool,
    volume: AtomicI16,
    gain: AtomicU32,
    setup: Mutex<Setup>,
    capture_changed: Mutex<Option<CaptureChanged>>,
}

/// The serial of a pair's mic: "WPODS" and the address.
pub(crate) fn serial_of(address: u64) -> String { format!("WPODS{address:012X}") }

/// One iso IN transfer waiting for its time.
struct Job {
    seq: u32,
    descriptors: Vec<u8>,
    packets: usize,
    due: Instant,
}

impl MicDevice {
    pub(crate) fn new(address: u64, name: &str, hd: bool) -> MicDevice { Self::with_jitter(address, name, hd, shared_jitter()) }

    pub(crate) fn with_jitter(address: u64, name: &str, hd: bool, jitter: Arc<Jitter>) -> MicDevice {
        let serial = serial_of(address);
        // At most 100 UTF-16 units of the name, as the C# substring.
        let units: Vec<u16> = name.encode_utf16().collect();
        let short = if units.len() > 100 { String::from_utf16_lossy(&units[..100]) } else { name.to_owned() };
        let product = format!("{}{short}", if hd { "HD, " } else { "A2DP, " });
        let [vid_lo, vid_hi] = VID.to_le_bytes();
        let [pid_lo, pid_hi] = PID.to_le_bytes();
        let device = [18, 0x01, 0x10, 0x01, 0x00, 0x00, 0x00, 64, vid_lo, vid_hi, pid_lo, pid_hi, 0x00, 0x01, 1, 2, 3, 1];
        let mut strings = HashMap::new();
        strings.insert(0, usbip::ENGLISH_LANGUAGES.to_vec());
        strings.insert(1, usbip::string_descriptor("WPods"));
        strings.insert(2, usbip::string_descriptor(&product));
        strings.insert(3, usbip::string_descriptor(&serial));
        strings.insert(4, usbip::string_descriptor("Headset"));
        let mut c: Vec<u8> = Vec::new();
        c.extend_from_slice(&[9, 0x02, 0, 0, 2, 1, 0, 0x80, 50]); // configuration: 2 interfaces, bus powered
        c.extend_from_slice(&[9, 0x04, 0, 0, 0, 0x01, 0x01, 0x00, 0]); // AC interface 0
        c.extend_from_slice(&[9, 0x24, 0x01, 0x00, 0x01, 39, 0, 1, 1]); // AC header, wTotalLength 9+12+9+9 = 39, AS interface 1
        c.extend_from_slice(&[12, 0x24, 0x02, 1, 0x01, 0x02, 0, 1, 0x00, 0x00, 0, 4]); // input terminal 1: microphone, mono, iTerminal 4
        c.extend_from_slice(&[9, 0x24, 0x03, 3, 0x01, 0x01, 0, 2, 0]); // output terminal 3: USB streaming, source FU 2
        c.extend_from_slice(&[9, 0x24, 0x06, 2, 1, 1, 0x03, 0x00, 0]); // feature unit 2: mute + volume, source IT 1
        c.extend_from_slice(&[9, 0x04, 1, 0, 0, 0x01, 0x02, 0x00, 0]); // AS interface 1 alt 0 (zero bandwidth)
        c.extend_from_slice(&[9, 0x04, 1, 1, 1, 0x01, 0x02, 0x00, 0]); // AS interface 1 alt 1
        c.extend_from_slice(&[7, 0x24, 0x01, 3, 1, 0x01, 0x00]); // AS general: terminal link 3, PCM
        c.extend_from_slice(&[11, 0x24, 0x02, 1, 1, 2, 16, 1, 0x80, 0xBB, 0x00]); // format type I: mono, 2 bytes, 16 bits, 48000 Hz
        c.extend_from_slice(&[9, 0x05, 0x81, 0x0D, 96, 0, 1, 0, 0]); // iso IN endpoint 1, synchronous, 96 bytes every 1 ms
        c.extend_from_slice(&[7, 0x25, 0x01, 0x01, 0, 0, 0]); // CS endpoint: sampling frequency control
        let total = c.len() as u16;
        c[2..4].copy_from_slice(&total.to_le_bytes());
        MicDevice {
            product,
            serial,
            device,
            config: c,
            strings,
            jitter,
            capturing: AtomicBool::new(false),
            peaks: Mutex::new((0, 0)),
            muted: AtomicBool::new(false),
            volume: AtomicI16::new(0),
            gain: AtomicU32::new(1f32.to_bits()),
            setup: Mutex::new(Setup::default()),
            capture_changed: Mutex::new(None),
        }
    }

    /// Called on the URB loop thread when an app starts (true) or stops (false) recording.
    pub(crate) fn set_capture_changed(&self, f: impl Fn(bool) + Send + Sync + 'static) { *lock(&self.capture_changed) = Some(Box::new(f)); }

    pub(crate) fn capturing(&self) -> bool { self.capturing.load(Ordering::SeqCst) }

    /// Queues PCM from the app (mono 48 kHz s16le) whose first sample is at `position` on the
    /// AirPods' clock. Dropped while no app records.
    pub(crate) fn push(&self, position: i64, pcm: &[u8]) {
        if !self.capturing() {
            return;
        }
        let samples: Vec<i16> = pcm.as_chunks::<2>().0.iter().map(|&b| i16::from_le_bytes(b)).collect();
        {
            let mut peaks = lock(&self.peaks);
            for &s in &samples {
                peaks.0 = peaks.0.max(i32::from(s).abs());
            }
        }
        self.jitter.push(&samples, position);
    }

    /// Serves usbaudio's requests on the caller's thread until the connection ends.
    pub(crate) fn serve(&self, stream: TcpStream) {
        let writer = match stream.try_clone() {
            Ok(w) => Arc::new(Mutex::new(w)),
            Err(e) => {
                log::info!(target: "mic", "USB/IP connection ended: {e}");
                self.end_serve(&stream);
                return;
            }
        };
        let pending: Arc<Mutex<HashSet<u32>>> = Arc::default();
        let (jobs, queued) = mpsc::channel::<Job>();
        let (finished_tx, finished) = mpsc::channel::<()>();
        // The pacer needs `self` for `fill`: scoped, so it borrows; joined at most 1 s after the end,
        // as in the C#, and in any case before the scope returns.
        thread::scope(|scope| {
            let pacer_pending = pending.clone();
            let pacer_writer = writer.clone();
            let pacer = thread::Builder::new().name("mic iso".into()).spawn_scoped(scope, move || {
                // SAFETY: raises the priority of the current thread.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                for job in queued {
                    wait_until(job.due);
                    if !lock(&pacer_pending).remove(&job.seq) {
                        continue; // unlinked
                    }
                    let result = self.fill(&job.descriptors, job.packets);
                    let frame = usbip::ret_iso(job.seq, 0, start_frame_of(job.packets), &job.descriptors, job.packets, true, Some(&result));
                    if lock(&pacer_writer).write_all(&frame).is_err() {
                        break; // connection closed
                    }
                }
                drop(finished_tx);
            });
            if let Err(e) = self.serve_loop(&stream, &writer, &pending, &jobs) {
                log::info!(target: "mic", "USB/IP connection ended: {e}");
            }
            drop(jobs);
            let _ = stream.shutdown(Shutdown::Both);
            if pacer.is_ok() {
                let _ = finished.recv_timeout(Duration::from_millis(1000));
            }
        });
        self.end_serve(&stream);
    }

    fn end_serve(&self, stream: &TcpStream) {
        let _ = stream.shutdown(Shutdown::Both);
        lock(&self.setup).configuration = 0;
        self.set_alt(0);
    }

    fn serve_loop(&self, stream: &TcpStream, writer: &Mutex<TcpStream>, pending: &Mutex<HashSet<u32>>, jobs: &mpsc::Sender<Job>) -> io::Result<()> {
        let send = |frame: &[u8]| lock(writer).write_all(frame);
        let mut reader = stream;
        let mut next_due: Option<Instant> = None;
        let mut header = [0u8; 48];
        loop {
            reader.read_exact(&mut header)?;
            let cmd = u32_at(&header, 0);
            let seq = u32_at(&header, 4);
            let dir = u32_at(&header, 12);
            let ep = u32_at(&header, 16);
            if cmd == CMD_UNLINK {
                let removed = lock(pending).remove(&u32_at(&header, 20));
                send(&usbip::ret_unlink_frame(seq, if removed { ECONNRESET } else { 0 }))?;
                continue;
            }
            if cmd != CMD_SUBMIT {
                return Err(io::Error::other(format!("unknown USB/IP command {cmd}")));
            }
            let length = u32_at(&header, 24);
            let packets = u32_at(&header, 32);
            let mut out_data = vec![0u8; if dir == 0 { length as usize } else { 0 }];
            reader.read_exact(&mut out_data)?;
            let mut descriptors = Vec::new();
            if packets != NO_ISO && packets > 0 {
                descriptors = vec![0u8; 16 * packets as usize];
                reader.read_exact(&mut descriptors)?;
            }
            if ep == 0 {
                let (data, status) = self.control(&header[40..48], &out_data);
                let data = data.map(|mut d| {
                    d.truncate(length as usize);
                    d
                });
                let actual = if dir == 0 {
                    if status == 0 { out_data.len() as u32 } else { 0 }
                } else {
                    data.as_ref().map_or(0, |d| d.len() as u32)
                };
                let payload = if dir == 1 { data.unwrap_or_default() } else { Vec::new() };
                send(&usbip::ret(seq, status, actual, &payload))?;
                continue;
            }
            if ep == 1 && dir == 1 && !descriptors.is_empty() {
                let now = Instant::now();
                let due = next_due.map_or(now, |d| d.max(now)) + Duration::from_millis(u64::from(packets));
                next_due = Some(due);
                lock(pending).insert(seq);
                let _ = jobs.send(Job { seq, descriptors, packets: packets as usize, due });
                continue;
            }
            send(&usbip::ret(seq, EPIPE, 0, &[]))?;
        }
    }

    /// One iso IN transfer: every packet full (its CMD length, even) with PCM from the jitter buffer.
    pub(crate) fn fill(&self, descriptors: &[u8], packets: usize) -> IsoResult {
        let (offsets, actual) = packet_layout(descriptors, packets);
        let total: i32 = actual.iter().sum();
        let mut data = vec![0u8; total as usize];
        if self.capturing() {
            let want = total as usize / 2;
            let mut pulled = vec![0f32; want];
            self.jitter.pull(&mut pulled);
            let mut peaks = lock(&self.peaks);
            for (i, &p) in pulled.iter().enumerate() {
                let s = self.scale(p as i16);
                peaks.1 = peaks.1.max(i32::from(s).abs());
                data[2 * i..2 * i + 2].copy_from_slice(&s.to_le_bytes());
            }
        }
        IsoResult { data, offsets, actual, status: vec![0; packets] }
    }

    /// Windows' mute and input volume for this mic (feature unit 2), applied to every sample sent.
    fn scale(&self, s: i16) -> i16 {
        if self.muted.load(Ordering::SeqCst) {
            return 0;
        }
        let gain = f32::from_bits(self.gain.load(Ordering::SeqCst));
        if gain == 1.0 { s } else { (f32::from(s) * gain) as i16 }
    }

    /// Answers a control request: (data, status), status 0 = OK, EPIPE = stall.
    pub(crate) fn control(&self, setup: &[u8], out_data: &[u8]) -> (Option<Vec<u8>>, i32) {
        let rt = setup[0];
        let req = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        if rt & 0x60 == 0 {
            return match req {
                0x06 => match value >> 8 {
                    1 => (Some(self.device.to_vec()), 0),
                    2 => (Some(self.config.clone()), 0),
                    3 => match self.strings.get(&(value as u8)) {
                        Some(s) => (Some(s.clone()), 0),
                        None => (None, EPIPE),
                    },
                    _ => (None, EPIPE),
                },
                0x05 => (None, 0),
                0x09 => {
                    lock(&self.setup).configuration = value as u8;
                    self.set_alt(0);
                    (None, 0)
                }
                0x08 => (Some(vec![lock(&self.setup).configuration]), 0),
                0x0B => {
                    if index == 1 {
                        self.set_alt(value as u8);
                        (None, 0)
                    } else if index == 0 && value == 0 {
                        (None, 0)
                    } else {
                        (None, EPIPE)
                    }
                }
                0x0A => (Some(vec![if index == 1 { lock(&self.setup).alt } else { 0 }]), 0),
                0x00 => (Some(vec![0, 0]), 0),
                0x01 | 0x03 => (None, 0),
                _ => (None, EPIPE),
            };
        }
        let recipient = rt & 0x1F;
        if recipient == 0x02 && value >> 8 == 0x01 && index as u8 == 0x81 {
            // Endpoint sampling frequency: only 48 kHz.
            if req == 0x01 {
                let rate = if out_data.len() >= 3 { u32::from(out_data[0]) | u32::from(out_data[1]) << 8 | u32::from(out_data[2]) << 16 } else { 0 };
                return if rate == RATE || rate == 0 { (None, 0) } else { (None, EPIPE) };
            }
            if matches!(req, 0x81..=0x83) {
                return (Some(vec![0x80, 0xBB, 0x00]), 0);
            }
            if req == 0x84 {
                return (Some(vec![1, 0, 0]), 0);
            }
        }
        if recipient == 0x01 && index >> 8 == 2 {
            // Feature unit 2: mute, and volume -60..0 dB in 1 dB steps.
            let selector = value >> 8;
            if selector == 1 {
                if req == 0x01 && !out_data.is_empty() {
                    let muted = out_data[0] != 0;
                    self.muted.store(muted, Ordering::SeqCst);
                    log::info!(target: "mic", "{}", if muted { "muted" } else { "unmuted" });
                }
                return if req == 0x01 { (None, 0) } else { (Some(vec![u8::from(self.muted.load(Ordering::SeqCst))]), 0) };
            }
            if selector == 2 {
                if req == 0x01 && out_data.len() >= 2 {
                    let volume = i16::from_le_bytes([out_data[0], out_data[1]]).clamp(MIN_VOLUME, 0);
                    self.volume.store(volume, Ordering::SeqCst);
                    let gain = 10f32.powf(f32::from(volume) / 256.0 / 20.0);
                    self.gain.store(gain.to_bits(), Ordering::SeqCst);
                    log::info!(target: "mic", "volume {} dB", one_decimal(f32::from(volume) / 256.0));
                }
                if req == 0x01 {
                    return (None, 0);
                }
                let v: i16 = match req {
                    0x81 => self.volume.load(Ordering::SeqCst),
                    0x82 => MIN_VOLUME,
                    0x84 => 256,
                    _ => 0,
                };
                return (Some(v.to_le_bytes().to_vec()), 0);
            }
        }
        log::warn!(target: "mic", "stall: control rt=0x{rt:02X} req=0x{req:02X} v=0x{value:04X} i=0x{index:04X}");
        (None, EPIPE)
    }

    fn set_alt(&self, alt: u8) {
        let was = self.capturing();
        let now = {
            let mut s = lock(&self.setup);
            s.alt = alt;
            s.configuration == 1 && s.alt == 1
        };
        if now == was {
            return;
        }
        let mut stats = String::new();
        if now {
            self.jitter.reset();
            *lock(&self.peaks) = (0, 0);
        } else {
            let s = self.jitter.stats();
            let peaks = lock(&self.peaks);
            stats = format!(
                ": {} samples from the app, {} sent, {} of them concealment or silence (no PCM in time), {} dropouts concealed, {} arrived too late, delay {} ms; peak in {}, out {}",
                s.received, s.sent, s.concealed, s.dropouts, s.trimmed, s.delay_ms, peaks.0, peaks.1
            );
        }
        self.capturing.store(now, Ordering::SeqCst);
        if now {
            log::info!(target: "mic", "capture started");
        } else {
            log::info!(target: "mic", "capture stopped{stats}");
        }
        if let Some(f) = lock(&self.capture_changed).as_ref() {
            f(now);
        }
    }
}

/// Offsets and lengths of an iso IN transfer's packets: each its CMD length, rounded down to whole samples.
fn packet_layout(descriptors: &[u8], packets: usize) -> (Vec<i32>, Vec<i32>) {
    let mut offsets = Vec::with_capacity(packets);
    let mut actual = Vec::with_capacity(packets);
    let mut total = 0;
    for i in 0..packets {
        offsets.push(total);
        let length = (u32_at(descriptors, 16 * i + 4) as i32) & !1;
        actual.push(length);
        total += length;
    }
    (offsets, actual)
}

/// `{v:0.#}`: at most one decimal, none when it is 0.
fn one_decimal(v: f32) -> String {
    let r = (v * 10.0).round() / 10.0;
    if r.fract() == 0.0 { format!("{}", r as i32) } else { format!("{r:.1}") }
}

/// The frame a transfer that just ended started in, as a host controller reports it (frame
/// numbers: see `winusb::now_frame`); usbaudio dates captured audio by it (an echoed 0 makes
/// recordings empty).
fn start_frame_of(packets: usize) -> u32 { (winusb::now_frame() - packets as i64) as u32 }

/// With 1 ms timer resolution, sleeping the last millisecond overshoots by under 1 ms, which the
/// host's request queue absorbs; spinning would cost CPU.
fn wait_until(due: Instant) {
    loop {
        let now = Instant::now();
        if now >= due {
            return;
        }
        thread::sleep((due - now).max(Duration::from_millis(1)));
    }
}

fn usb_device() -> String { format!(r"USB\VID_{VID:04X}&PID_{PID:04X}") }

/// Forgets Windows' device nodes of the mic with `serial`, so the next attach gets a fresh
/// endpoint with the new name instead of Windows' cached one.
pub(crate) fn forget_devnodes(serial: &str) {
    let parent = format!(r"{}\{serial}", usb_device());
    // The detach is not instant: wait until Windows has unplugged the device (only hidden nodes are forgotten).
    for _ in 0..30 {
        if !radio_driver::is_present(&parent) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let removed = radio_driver::forget_hidden_subtree(&parent, true, false);
    log::info!(target: "mic", "forgot {removed} device nodes of {parent}");
}

/// Forgets every pair's mic devnodes; wair-pods serials only, as other devices may share the test ID.
pub(crate) fn forget_all_devnodes() {
    let device = usb_device();
    let Some(key) = Key::open(&format!(r"SYSTEM\CurrentControlSet\Enum\{device}")).ok().flatten() else { return };
    for serial in key.subkey_names().unwrap_or_default() {
        if serial.len() >= 5 && serial[..5].eq_ignore_ascii_case("WPODS") {
            radio_driver::forget_hidden_subtree(&format!(r"{device}\{serial}"), true, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    const ADDRESS: u64 = 0x0011_2233_4455;

    fn mic() -> MicDevice { MicDevice::with_jitter(ADDRESS, "Test Pods", false, Arc::new(Jitter::new())) }

    fn setup(rt: u8, req: u8, value: u16, index: u16, length: u16) -> [u8; 8] {
        let mut s = [rt, req, 0, 0, 0, 0, 0, 0];
        s[2..4].copy_from_slice(&value.to_le_bytes());
        s[4..6].copy_from_slice(&index.to_le_bytes());
        s[6..8].copy_from_slice(&length.to_le_bytes());
        s
    }

    fn descriptors(lengths: &[u32]) -> Vec<u8> {
        let mut d = vec![0u8; 16 * lengths.len()];
        let mut offset = 0;
        for (i, &l) in lengths.iter().enumerate() {
            usbip::put_u32(&mut d, 16 * i, offset);
            usbip::put_u32(&mut d, 16 * i + 4, l);
            offset += l;
        }
        d
    }

    /// Walks the configuration descriptor: (type, bytes) of each descriptor.
    fn walk(c: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < c.len() {
            let n = c[at] as usize;
            out.push((c[at + 1], c[at..at + n].to_vec()));
            at += n;
        }
        out
    }

    #[test]
    fn names_and_serial() {
        let m = mic();
        assert_eq!(m.serial, "WPODS001122334455");
        assert_eq!(serial_of(0xA1B2_C3D4_E5F6), "WPODSA1B2C3D4E5F6");
        assert_eq!(m.product, "A2DP, Test Pods");
        assert_eq!(MicDevice::with_jitter(1, "X", true, Arc::new(Jitter::new())).product, "HD, X");
        let long = "n".repeat(150);
        assert_eq!(MicDevice::with_jitter(1, &long, false, Arc::new(Jitter::new())).product.len(), 6 + 100);
        assert_eq!(m.control(&setup(0x80, 6, 0x0302, 0x0409, 255), &[]).0.unwrap(), usbip::string_descriptor("A2DP, Test Pods"));
        assert_eq!(m.control(&setup(0x80, 6, 0x0303, 0x0409, 255), &[]).0.unwrap(), usbip::string_descriptor("WPODS001122334455"));
        assert_eq!(m.control(&setup(0x80, 6, 0x0304, 0x0409, 255), &[]).0.unwrap(), usbip::string_descriptor("Headset"));
        assert_eq!(m.control(&setup(0x80, 6, 0x0301, 0x0409, 255), &[]).0.unwrap(), usbip::string_descriptor("WPods"));
        assert_eq!(m.control(&setup(0x80, 6, 0x0300, 0, 255), &[]).0.unwrap(), usbip::ENGLISH_LANGUAGES);
        assert_eq!(m.control(&setup(0x80, 6, 0x0305, 0x0409, 255), &[]), (None, EPIPE));
        assert_eq!(usb_device(), r"USB\VID_1209&PID_0001");
    }

    #[test]
    fn usb_audio_descriptors() {
        let m = mic();
        assert_eq!(m.device, [18, 1, 0x10, 0x01, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0x00, 0x01, 1, 2, 3, 1]);
        let c = &m.config;
        assert_eq!(c.len(), 9 + 9 + 9 + 12 + 9 + 9 + 9 + 9 + 7 + 11 + 9 + 7);
        assert_eq!(usize::from(u16::from_le_bytes([c[2], c[3]])), c.len());
        let parts = walk(c);
        let kinds: Vec<u8> = parts.iter().map(|p| p.0).collect();
        assert_eq!(kinds, [0x02, 0x04, 0x24, 0x24, 0x24, 0x24, 0x04, 0x04, 0x24, 0x24, 0x05, 0x25]);
        // The AC header's wTotalLength covers the header and the three units.
        let header = &parts[2].1;
        assert_eq!(u16::from_le_bytes([header[5], header[6]]), 9 + 12 + 9 + 9);
        // Format type I: mono, 16 bits, 48000 Hz.
        let format = &parts[9].1;
        assert_eq!((format[4], format[6]), (1, 16));
        assert_eq!(u32::from(format[8]) | u32::from(format[9]) << 8 | u32::from(format[10]) << 16, 48000);
        // Iso IN endpoint 0x81, synchronous, 96 bytes (1 ms of mono 48 kHz s16) every frame.
        let ep = &parts[10].1;
        assert_eq!((ep[2], ep[3], u16::from_le_bytes([ep[4], ep[5]]), ep[6]), (0x81, 0x0D, 96, 1));
        // GET_DESCRIPTOR answers with the descriptors; the server cuts them to the request's length.
        assert_eq!(m.control(&setup(0x80, 6, 0x0100, 0, 18), &[]).0.unwrap(), m.device);
        assert_eq!(m.control(&setup(0x80, 6, 0x0200, 0, 9), &[]).0.unwrap(), m.config);
    }

    #[test]
    fn capture_follows_configuration_and_alternate_setting() {
        let m = mic();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let c = calls.clone();
        m.set_capture_changed(move |on| c.lock().unwrap().push(on));
        // Alt 1 before the configuration: not capturing.
        assert_eq!(m.control(&setup(0x01, 0x0B, 1, 1, 0), &[]), (None, 0));
        assert!(!m.capturing());
        assert_eq!(m.control(&setup(0x01, 0x0A, 0, 1, 1), &[]).0.unwrap(), [1]);
        m.control(&setup(0x00, 0x09, 1, 0, 0), &[]);
        assert_eq!(m.control(&setup(0x80, 0x08, 0, 0, 1), &[]).0.unwrap(), [1]);
        assert!(!m.capturing(), "SET_CONFIGURATION resets the alternate setting");
        m.control(&setup(0x01, 0x0B, 1, 1, 0), &[]);
        assert!(m.capturing());
        m.control(&setup(0x01, 0x0B, 1, 1, 0), &[]);
        m.control(&setup(0x01, 0x0B, 0, 1, 0), &[]);
        assert!(!m.capturing());
        assert_eq!(*calls.lock().unwrap(), [true, false]);
        // Interface 0 has only alt 0.
        assert_eq!(m.control(&setup(0x01, 0x0B, 0, 0, 0), &[]), (None, 0));
        assert_eq!(m.control(&setup(0x01, 0x0B, 1, 0, 0), &[]), (None, EPIPE));
        assert_eq!(m.control(&setup(0x80, 0x00, 0, 0, 2), &[]).0.unwrap(), [0, 0]);
        assert_eq!(m.control(&setup(0x00, 0x05, 7, 0, 0), &[]), (None, 0));
        assert_eq!(m.control(&setup(0x00, 0x07, 0, 0, 0), &[]), (None, EPIPE));
    }

    #[test]
    fn sampling_frequency_and_feature_unit() {
        let m = mic();
        // Endpoint 0x81 sampling frequency: 48 kHz only.
        assert_eq!(m.control(&setup(0x22, 0x01, 0x0100, 0x81, 3), &[0x80, 0xBB, 0x00]), (None, 0));
        assert_eq!(m.control(&setup(0x22, 0x01, 0x0100, 0x81, 3), &[0x44, 0xAC, 0x00]), (None, EPIPE));
        assert_eq!(m.control(&setup(0xA2, 0x81, 0x0100, 0x81, 3), &[]).0.unwrap(), [0x80, 0xBB, 0x00]);
        assert_eq!(m.control(&setup(0xA2, 0x84, 0x0100, 0x81, 3), &[]).0.unwrap(), [1, 0, 0]);
        // Feature unit 2 (interface 0): mute.
        assert_eq!(m.control(&setup(0x21, 0x01, 0x0100, 0x0200, 1), &[1]), (None, 0));
        assert_eq!(m.control(&setup(0xA1, 0x81, 0x0100, 0x0200, 1), &[]).0.unwrap(), [1]);
        assert_eq!(m.scale(1000), 0);
        m.control(&setup(0x21, 0x01, 0x0100, 0x0200, 1), &[0]);
        assert_eq!(m.scale(1000), 1000);
        // Volume: clamped to -60..0 dB, applied as linear gain.
        m.control(&setup(0x21, 0x01, 0x0200, 0x0200, 2), &(-6i16 * 256).to_le_bytes());
        assert_eq!(m.control(&setup(0xA1, 0x81, 0x0200, 0x0200, 2), &[]).0.unwrap(), (-6i16 * 256).to_le_bytes());
        assert_eq!(m.scale(10000), 5011);
        m.control(&setup(0x21, 0x01, 0x0200, 0x0200, 2), &(-100i16 * 256).to_le_bytes());
        assert_eq!(m.control(&setup(0xA1, 0x81, 0x0200, 0x0200, 2), &[]).0.unwrap(), MIN_VOLUME.to_le_bytes());
        m.control(&setup(0x21, 0x01, 0x0200, 0x0200, 2), &(5i16 * 256).to_le_bytes());
        assert_eq!(m.scale(1234), 1234);
        assert_eq!(m.control(&setup(0xA1, 0x82, 0x0200, 0x0200, 2), &[]).0.unwrap(), MIN_VOLUME.to_le_bytes());
        assert_eq!(m.control(&setup(0xA1, 0x84, 0x0200, 0x0200, 2), &[]).0.unwrap(), 256i16.to_le_bytes());
        assert_eq!(m.control(&setup(0xA1, 0x83, 0x0200, 0x0200, 2), &[]).0.unwrap(), [0, 0]);
        // Anything else stalls.
        assert_eq!(m.control(&setup(0xA1, 0x81, 0x0300, 0x0200, 2), &[]), (None, EPIPE));
        assert_eq!(one_decimal(-6.0), "-6");
        assert_eq!(one_decimal(-12.5), "-12.5");
        assert_eq!(one_decimal(0.0), "0");
    }

    #[test]
    fn packet_sizing() {
        let m = mic();
        let d = descriptors(&[96, 97, 0, 95]);
        let r = m.fill(&d, 4);
        assert_eq!(r.offsets, [0, 96, 192, 192]);
        assert_eq!(r.actual, [96, 96, 0, 94]);
        assert_eq!(r.status, [0, 0, 0, 0]);
        // Not capturing: silence of the full size.
        assert_eq!(r.data, vec![0u8; 286]);
    }

    #[test]
    fn jitter_feed() {
        let time = Arc::new(Mutex::new(0.0f64));
        let t = time.clone();
        let jitter = Arc::new(Jitter::with_clock(Arc::new(move || *t.lock().unwrap())));
        let m = MicDevice::with_jitter(ADDRESS, "P", false, jitter.clone());
        let pcm: Vec<u8> = std::iter::repeat_n(2000i16.to_le_bytes(), 4800).flatten().collect();
        // Dropped while nothing records.
        m.push(0, &pcm);
        assert_eq!(jitter.stats().received, 0);
        m.control(&setup(0x00, 0x09, 1, 0, 0), &[]);
        m.control(&setup(0x01, 0x0B, 1, 1, 0), &[]);
        m.push(0, &pcm[..pcm.len() - 1]); // an odd byte is ignored
        assert_eq!(jitter.stats().received, 4800 - 1);
        m.push(4799, &pcm[..2]);
        // Pulled once due; 10 ms packets of 480 samples.
        let d = descriptors(&[960; 10]);
        let mut loud = 0;
        for _ in 0..20 {
            *time.lock().unwrap() += 0.01;
            let r = m.fill(&d, 10);
            assert_eq!(r.data.len(), 9600);
            loud += r.data.as_chunks::<2>().0.iter().filter(|&&s| i16::from_le_bytes(s) > 1000).count();
        }
        assert!(loud > 0, "the pushed PCM plays out");
        assert_eq!(jitter.stats().sent, 20 * 4800);
        assert!(lock(&m.peaks).0 == 2000 && lock(&m.peaks).1 > 1000);
        // Muted: zeros, while the jitter buffer is still pulled.
        m.control(&setup(0x21, 0x01, 0x0100, 0x0200, 1), &[1]);
        assert!(m.fill(&d, 10).data.iter().all(|&b| b == 0));
        assert_eq!(jitter.stats().sent, 21 * 4800);
    }

    fn submit(seq: u32, dir: u32, ep: u32, length: u32, packets: u32, setup: [u8; 8]) -> Vec<u8> {
        let mut h = vec![0u8; 48];
        usbip::put_u32(&mut h, 0, CMD_SUBMIT);
        usbip::put_u32(&mut h, 4, seq);
        usbip::put_u32(&mut h, 12, dir);
        usbip::put_u32(&mut h, 16, ep);
        usbip::put_u32(&mut h, 24, length);
        usbip::put_u32(&mut h, 32, packets);
        h[40..48].copy_from_slice(&setup);
        h
    }

    fn read_frame(s: &mut TcpStream, extra: usize) -> Vec<u8> {
        let mut f = vec![0u8; 48 + extra];
        s.read_exact(&mut f).unwrap();
        f
    }

    /// One RET_SUBMIT (with its data and iso descriptors) or RET_UNLINK.
    fn read_any(s: &mut TcpStream) -> Vec<u8> {
        let mut header = [0u8; 48];
        s.read_exact(&mut header).unwrap();
        let mut rest = Vec::new();
        if u32_at(&header, 0) == usbip::RET_SUBMIT {
            let packets = u32_at(&header, 32);
            let descriptors = if packets == NO_ISO { 0 } else { 16 * packets as usize };
            rest = vec![0u8; u32_at(&header, 24) as usize + descriptors];
            s.read_exact(&mut rest).unwrap();
        }
        [header.to_vec(), rest].concat()
    }

    #[test]
    fn serves_usbip_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut host = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        let m = Arc::new(mic());
        let ended = Arc::new(AtomicUsize::new(0));
        let serving = {
            let (m, ended) = (m.clone(), ended.clone());
            thread::spawn(move || {
                m.serve(server);
                ended.fetch_add(1, Ordering::SeqCst);
            })
        };
        // GET_DESCRIPTOR(device), cut to 8 bytes.
        host.write_all(&submit(1, 1, 0, 8, NO_ISO, setup(0x80, 6, 0x0100, 0, 8))).unwrap();
        let f = read_frame(&mut host, 8);
        assert_eq!((u32_at(&f, 0), u32_at(&f, 4), u32_at(&f, 20), u32_at(&f, 24)), (usbip::RET_SUBMIT, 1, 0, 8));
        assert_eq!(f[48..], m.device[..8]);
        // SET_CONFIGURATION 1 and SET_INTERFACE 1 alt 1: capture starts.
        host.write_all(&submit(2, 0, 0, 0, NO_ISO, setup(0x00, 9, 1, 0, 0))).unwrap();
        read_frame(&mut host, 0);
        host.write_all(&submit(3, 0, 0, 0, NO_ISO, setup(0x01, 0x0B, 1, 1, 0))).unwrap();
        read_frame(&mut host, 0);
        assert!(m.capturing());
        // Sampling frequency (OUT data follows the header).
        let mut out = submit(4, 0, 0, 3, NO_ISO, setup(0x22, 1, 0x0100, 0x81, 3));
        out.extend_from_slice(&[0x80, 0xBB, 0x00]);
        host.write_all(&out).unwrap();
        let f = read_frame(&mut host, 0);
        assert_eq!((u32_at(&f, 20), u32_at(&f, 24)), (0, 3));
        // Two iso IN transfers of 2 x 96 bytes, the second unlinked before it is due.
        let start = Instant::now();
        let d = descriptors(&[96, 96]);
        let mut iso = submit(5, 1, 1, 192, 2, [0; 8]);
        iso.extend_from_slice(&d);
        host.write_all(&iso).unwrap();
        let mut iso = submit(6, 1, 1, 192, 2, [0; 8]);
        iso.extend_from_slice(&d);
        host.write_all(&iso).unwrap();
        let mut unlink = vec![0u8; 48];
        usbip::put_u32(&mut unlink, 0, CMD_UNLINK);
        usbip::put_u32(&mut unlink, 4, 7);
        usbip::put_u32(&mut unlink, 20, 6);
        host.write_all(&unlink).unwrap();
        // The unlink is answered at once; the first transfer completes about 2 ms after its submit.
        let frames = [read_any(&mut host), read_any(&mut host)];
        let unlinked = frames.iter().find(|f| u32_at(f, 0) == usbip::RET_UNLINK).unwrap();
        assert_eq!((u32_at(unlinked, 4), u32_at(unlinked, 20) as i32), (7, ECONNRESET));
        let ret = frames.iter().find(|f| u32_at(f, 0) == usbip::RET_SUBMIT).unwrap();
        assert_eq!((u32_at(ret, 4), u32_at(ret, 24), u32_at(ret, 32), u32_at(ret, 36)), (5, 192, 2, 0));
        assert!(start.elapsed() >= Duration::from_millis(1));
        // An endpoint that does not exist stalls.
        host.write_all(&submit(8, 1, 2, 4, NO_ISO, [0; 8])).unwrap();
        let f = read_frame(&mut host, 0);
        assert_eq!((u32_at(&f, 4), u32_at(&f, 20) as i32), (8, EPIPE));
        // The host goes away: the mic stops capturing.
        drop(host);
        serving.join().unwrap();
        assert_eq!(ended.load(Ordering::SeqCst), 1);
        assert!(!m.capturing());
    }
}
