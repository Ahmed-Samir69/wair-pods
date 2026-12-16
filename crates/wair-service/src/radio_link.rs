//! The Bluetooth adapter as usbip-win2 sees it (`RadioLink.cs`): runs Windows' USB/IP requests on
//! the WinUSB-bound radio, one worker per pipe (in-order completion, as on a real host
//! controller). HCI events and ACL data go through [`HciProxy`].
//!
//! The radio is a [`RadioDevice`] ([`WinUsbRadio`] in the service, a fake in the tests); its
//! isochronous pipes are [`IsoChannel`]s.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use crate::hci::proxy::{AclSender, Clock, CommandSender, HciProxy, ProxyListener};
use crate::hci::voice::VoiceLinkInfo;
use crate::realtime::AudioThread;
use crate::usbip::{self, CMD_SUBMIT, CMD_UNLINK, ECONNRESET, EPIPE, NO_ISO, u32_at};
use crate::winusb::{self, Interface, IsoDone, IsoPipe, IsoResult, Urb, WinUsbDevice, hex};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

/// One isochronous pipe (`IsoPipe`) as the link uses it.
pub(crate) trait IsoChannel: Send + Sync {
    fn interface(&self) -> Interface;
    /// Starts a transfer; failures complete it through the pipe's `IsoDone` with an errno.
    fn submit(&self, u: Arc<Urb>);
    fn cancel(&self, u: &Urb);
    /// Aborts what is in flight and waits for the completions.
    fn close(&self);
}

impl IsoChannel for IsoPipe {
    fn interface(&self) -> Interface { IsoPipe::interface(self) }

    fn submit(&self, u: Arc<Urb>) { IsoPipe::submit(self, u) }

    fn cancel(&self, u: &Urb) { IsoPipe::cancel(self, u) }

    fn close(&self) { IsoPipe::close(self) }
}

/// The WinUSB-bound radio (`WinUsbDevice`) as the link uses it. Transfers return Win32 errors.
pub(crate) trait RadioDevice: Send + Sync {
    fn device_descriptor(&self) -> &[u8];
    fn config_descriptor(&self) -> &[u8];
    /// The virtual adapter's serial.
    fn serial(&self) -> &str;
    /// Opened on one function of a combined device.
    fn is_function(&self) -> bool;
    fn interface_count(&self) -> usize;
    fn interface(&self, index: usize) -> Interface;
    /// The interface whose current alternate setting has `pipe`.
    fn pipe_interface(&self, pipe: u8) -> Option<Interface>;
    /// A control request (`setup` = the 8-byte setup packet, little-endian): (Win32 error, bytes).
    fn control(&self, setup: u64, buffer: &mut [u8]) -> (i32, u32);
    fn read(&self, iface: Interface, pipe: u8, buffer: &mut [u8]) -> (i32, u32);
    fn write(&self, iface: Interface, pipe: u8, data: &[u8]) -> (i32, u32);
    fn abort(&self, iface: Interface, pipe: u8);
    fn reset_pipe(&self, iface: Interface, pipe: u8);
    /// Selects an alternate setting: the Win32 error (0 = ok).
    fn set_alternate(&self, index: usize, alt: u8) -> i32;
    /// The isochronous IN and OUT pipes of the interface's current alternate setting (0 when none).
    fn iso_pipes(&self, index: usize) -> (u8, u8);
    fn open_iso(&self, iface: Interface, pipe: u8, done: IsoDone, continuous_out: bool) -> io::Result<Arc<dyn IsoChannel>>;
}

/// The radio on WinUSB.
pub(crate) struct WinUsbRadio(pub(crate) Arc<WinUsbDevice>);

impl RadioDevice for WinUsbRadio {
    fn device_descriptor(&self) -> &[u8] { self.0.device_descriptor() }

    fn config_descriptor(&self) -> &[u8] { self.0.config_descriptor() }

    fn serial(&self) -> &str { self.0.serial() }

    fn is_function(&self) -> bool { self.0.is_function() }

    fn interface_count(&self) -> usize { self.0.interfaces().len() }

    fn interface(&self, index: usize) -> Interface { self.0.interfaces()[index] }

    fn pipe_interface(&self, pipe: u8) -> Option<Interface> { self.0.try_get_pipe_interface(pipe) }

    fn control(&self, setup: u64, buffer: &mut [u8]) -> (i32, u32) { self.0.control(setup, buffer) }

    fn read(&self, iface: Interface, pipe: u8, buffer: &mut [u8]) -> (i32, u32) { self.0.read(iface, pipe, buffer) }

    fn write(&self, iface: Interface, pipe: u8, data: &[u8]) -> (i32, u32) { self.0.write(iface, pipe, data) }

    fn abort(&self, iface: Interface, pipe: u8) { WinUsbDevice::abort(iface, pipe) }

    fn reset_pipe(&self, iface: Interface, pipe: u8) { WinUsbDevice::reset(iface, pipe) }

    fn set_alternate(&self, index: usize, alt: u8) -> i32 { self.0.set_alternate(index, alt) }

    fn iso_pipes(&self, index: usize) -> (u8, u8) { self.0.iso_pipes(index) }

    fn open_iso(&self, iface: Interface, pipe: u8, done: IsoDone, continuous_out: bool) -> io::Result<Arc<dyn IsoChannel>> {
        Ok(Arc::new(IsoPipe::new(&self.0, iface, pipe, done, continuous_out)?))
    }
}

/// mSBC frame of silence (57 bytes; ffmpeg sbc -msbc of 16 kHz zeros) and the H2 header's sequence bytes.
const MSBC_SILENCE: [u8; 57] = [
    0xAD, 0x00, 0x00, 0xC5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D,
    0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6,
    0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6C,
];
const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];
/// How long Windows' driver may take to set the adapter up after the first SET_CONFIGURATION.
const SETUP_MS: u64 = 30_000;
/// HD voice: our own voice link streams on the call audio interface while Windows has none. Each
/// SCO packet in is answered with one out, keeping the controller's rate and timing; 2-frame IN
/// URBs space sparse transparent packets evenly, while CVSD's PCM fills every frame in one
/// continuous OUT stream.
const TRANSPARENT_URBS: usize = 8;
const TRANSPARENT_FRAMES: usize = 2;
const CVSD_URBS: usize = 8;
const CVSD_FRAMES: usize = 8;
/// CVSD's SCO packets carry 48 bytes of PCM (3 frames with the header); the OUT stream starts that many ahead.
const CVSD_PACKET_BYTES: u8 = 48;
const CVSD_LEAD_PACKETS: usize = 4;
/// Failed IN URBs in a row after which the voice stream gives up.
const MAX_VOICE_FAILURES: usize = 20;

/// The HCI interface is the first whose default setting has an interrupt IN (HCI events, the
/// first one) and bulk IN and OUT pipes (ACL data): interface 0, or 2 on Apple adapters with
/// keyboard and mouse interfaces first. (events, ACL in, ACL out); the usual pipes if none is found.
pub(crate) fn find_hci_pipes(c: &[u8]) -> (u8, u8, u8) {
    let (mut events, mut acl_in, mut acl_out) = (0u8, 0u8, 0u8);
    let mut in_default = false;
    let mut at = 0;
    while at + 2 <= c.len() && c[at] > 0 {
        if c[at + 1] == 4 && at + 4 <= c.len() {
            if events != 0 && acl_in != 0 && acl_out != 0 {
                break;
            }
            in_default = c[at + 3] == 0;
            (events, acl_in, acl_out) = (0, 0, 0);
        } else if c[at + 1] == 5 && in_default && at + 4 <= c.len() {
            let address = c[at + 2];
            let kind = c[at + 3] & 3;
            if kind == 3 && address & 0x80 != 0 {
                if events == 0 {
                    events = address;
                }
            } else if kind == 2 && address & 0x80 != 0 {
                acl_in = address;
            } else if kind == 2 {
                acl_out = address;
            }
        }
        at += usize::from(c[at]);
    }
    if events != 0 && acl_in != 0 && acl_out != 0 { (events, acl_in, acl_out) } else { (0x81, 0x82, 0x02) }
}

/// Silence for one SCO payload: an mSBC frame of silence when the call carries mSBC (the AirPods'
/// packets start with the H2 header), else zero PCM.
fn silence_payload(length: usize, incoming: &[u8], sequence: &mut usize) -> Vec<u8> {
    let mut payload = vec![0u8; length];
    let msbc = length >= 2 + MSBC_SILENCE.len() && incoming.len() >= 3 && incoming[0] == 0x01 && incoming[1] & 0x0F == 0x08 && incoming[2] == 0xAD;
    if msbc {
        payload[0] = 0x01;
        payload[1] = H2_SEQUENCE[*sequence];
        *sequence = (*sequence + 1) % H2_SEQUENCE.len();
        payload[2..2 + MSBC_SILENCE.len()].copy_from_slice(&MSBC_SILENCE);
    }
    payload
}

/// The SCO packet headers of the incoming call audio stream, parsed across transfers, for the
/// silence sent while Windows sends nothing out.
#[derive(Default)]
struct SilenceMaker {
    header: [u8; 3],
    have: usize,
    skip: usize,
    sequence: usize,
}

impl SilenceMaker {
    fn reset(&mut self) {
        self.have = 0;
        self.skip = 0;
    }

    /// One silent packet per SCO packet that came in: same handle (flags cleared) and length.
    /// (packets, count).
    fn feed(&mut self, result: &IsoResult, packets: usize) -> (Vec<u8>, usize) {
        let mut silence = Vec::new();
        let mut count = 0;
        for i in 0..packets.min(result.status.len()) {
            if result.status[i] != 0 {
                continue;
            }
            let start = result.offsets[i].max(0) as usize;
            let end = (start + result.actual[i].max(0) as usize).min(result.data.len());
            for b in start..end {
                if self.skip > 0 {
                    self.skip -= 1;
                    continue;
                }
                self.header[self.have] = result.data[b];
                self.have += 1;
                if self.have < 3 {
                    continue;
                }
                self.have = 0;
                let length = self.header[2];
                self.skip = usize::from(length);
                silence.push(self.header[0]);
                silence.push(self.header[1] & 0x0F);
                silence.push(length);
                silence.extend_from_slice(&silence_payload(usize::from(length), &result.data[b + 1..], &mut self.sequence));
                count += 1;
            }
        }
        (silence, count)
    }
}

/// Our voice link's incoming SCO packets, parsed across transfers (its IN pipe's completer only).
struct VoiceParse {
    header: [u8; 3],
    header_have: usize,
    packet: [u8; 255],
    packet_have: usize,
    remaining: usize,
    failures: usize,
    /// SCO packets by packet status flag (0 good, 1 possibly invalid, 2 no data, 3 partly lost), and bytes.
    status: [i64; 4],
    bytes: i64,
}

impl Default for VoiceParse {
    fn default() -> Self {
        Self { header: [0; 3], header_have: 0, packet: [0; 255], packet_have: 0, remaining: 0, failures: 0, status: [0; 4], bytes: 0 }
    }
}

impl VoiceParse {
    /// Lost data: the SCO packet being parsed is dropped and the next one starts anew.
    fn drop_packet(&mut self) {
        self.header_have = 0;
        self.packet_have = 0;
        self.remaining = 0;
    }

    /// The payloads of the SCO packets of `handle` in one IN transfer (the uplink); `on_header`
    /// is called with each packet's length as its header arrives.
    fn feed(&mut self, result: &IsoResult, packets: usize, handle: u16, mut on_header: impl FnMut(usize)) -> Vec<u8> {
        let mut uplink = Vec::new();
        for i in 0..packets.min(result.status.len()) {
            if result.status[i] != 0 {
                self.drop_packet();
                continue;
            }
            let start = result.offsets[i].max(0) as usize;
            let end = (start + result.actual[i].max(0) as usize).min(result.data.len());
            for &byte in &result.data[start..end] {
                if self.remaining > 0 {
                    self.packet[self.packet_have] = byte;
                    self.packet_have += 1;
                    self.remaining -= 1;
                    if self.remaining == 0 {
                        uplink.extend_from_slice(&self.packet[..self.packet_have]);
                        self.packet_have = 0;
                    }
                    continue;
                }
                self.header[self.header_have] = byte;
                self.header_have += 1;
                if self.header_have < 3 {
                    continue;
                }
                self.header_have = 0;
                if u16::from(self.header[0]) | u16::from(self.header[1] & 0x0F) << 8 != handle {
                    // Out of step after lost data: SCO packets start on a frame, so the rest of this one is skipped.
                    break;
                }
                self.remaining = usize::from(self.header[2]);
                self.status[usize::from((self.header[1] >> 4) & 3)] += 1;
                self.bytes += self.remaining as i64;
                on_header(self.remaining);
            }
        }
        uplink
    }
}

/// CVSD's PCM fills every frame: the OUT stream's first write starts with CVSD_LEAD_PACKETS of
/// silence, so each later completion's packets join it before it runs dry.
fn cvsd_lead(handle: u16) -> Vec<u8> {
    let size = 3 + usize::from(CVSD_PACKET_BYTES);
    let mut lead = vec![0u8; CVSD_LEAD_PACKETS * size];
    for at in (0..lead.len()).step_by(size) {
        lead[at..at + 2].copy_from_slice(&handle.to_le_bytes());
        lead[at + 2] = CVSD_PACKET_BYTES;
    }
    lead
}

thread_local! {
    /// This thread holds the link's iso lock (C#'s lock is reentrant: an iso submit that fails at
    /// once completes on the submitting thread).
    static ISO_HELD: Cell<bool> = const { Cell::new(false) };
}

/// Iso pipes of Windows' URBs, the silence state and the voice link's interface.
struct IsoState {
    /// Iso pipes whose open failure was already logged for the current alternate setting.
    open_failed: HashSet<u8>,
    pipes: HashMap<u8, Arc<dyn IsoChannel>>,
    /// Our silence packets so far in this alternate setting.
    silence_packets: i64,
    silence: SilenceMaker,
    /// The session ended: no voice link starts any more.
    voice_closed: bool,
    /// The interface our voice link streams on.
    voice_interface: usize,
}

struct IsoGuard<'a>(MutexGuard<'a, IsoState>);

impl<'a> IsoGuard<'a> {
    fn new(g: MutexGuard<'a, IsoState>) -> Self {
        ISO_HELD.set(true);
        Self(g)
    }
}

impl Drop for IsoGuard<'_> {
    fn drop(&mut self) { ISO_HELD.set(false); }
}

impl Deref for IsoGuard<'_> {
    type Target = IsoState;
    fn deref(&self) -> &IsoState { &self.0 }
}

impl DerefMut for IsoGuard<'_> {
    fn deref_mut(&mut self) -> &mut IsoState { &mut self.0 }
}

/// Our voice link while it streams (`_voice`, `_voiceIn`, `_voiceOut`).
#[derive(Clone)]
struct VoiceCurrent {
    id: u64,
    info: VoiceLinkInfo,
    input: Arc<dyn IsoChannel>,
    output: Arc<dyn IsoChannel>,
}

/// A worker's queue (`BlockingCollection<Urb>`).
#[derive(Default)]
struct UrbQueue {
    items: Mutex<(VecDeque<Arc<Urb>>, bool)>,
    ready: Condvar,
}

enum Taken {
    Urb(Arc<Urb>),
    TimedOut,
    /// Completed for adding and empty.
    Completed,
}

impl UrbQueue {
    fn add(&self, u: Arc<Urb>) {
        let mut q = lock(&self.items);
        if !q.1 {
            q.0.push_back(u);
            self.ready.notify_one();
        }
    }

    fn complete_adding(&self) {
        lock(&self.items).1 = true;
        self.ready.notify_all();
    }

    fn take(&self, timeout: Option<Duration>) -> Taken {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut q = lock(&self.items);
        loop {
            if let Some(u) = q.0.pop_front() {
                return Taken::Urb(u);
            }
            if q.1 {
                return Taken::Completed;
            }
            q = match deadline {
                None => self.ready.wait(q).unwrap_or_else(PoisonError::into_inner),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return Taken::TimedOut;
                    }
                    self.ready.wait_timeout(q, d - now).unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }
}

/// What one transfer returns to Windows, and IN data taken from the proxy's queues (with whether
/// it ended a packet, to put it back if Windows cancels).
struct Completion {
    status: i32,
    got: u32,
    data: Vec<u8>,
    taken: bool,
    ended: bool,
}

impl Completion {
    fn status(status: i32) -> Self { Self { status, got: 0, data: Vec::new(), taken: false, ended: false } }
}

type ResetRequested = Arc<dyn Fn() + Send + Sync>;

pub(crate) struct RadioLink {
    weak: Weak<RadioLink>,
    stream: TcpStream,
    writer: Mutex<TcpStream>,
    device: Arc<dyn RadioDevice>,
    hci: Arc<HciProxy>,
    clock: Arc<dyn Clock>,
    queues: Mutex<HashMap<u8, Arc<UrbQueue>>>,
    workers: Mutex<Vec<Receiver<()>>>,
    live: Mutex<HashMap<u32, Arc<Urb>>>,
    iso: Mutex<IsoState>,
    /// Call audio ended since the last SET_INTERFACE.
    call_audio_ended: AtomicBool,
    /// Windows sent call audio out in this alternate setting.
    windows_sends_out: AtomicBool,
    event_pipe: u8,
    acl_in: u8,
    acl_out: u8,
    lost: AtomicBool,
    /// When Windows first configured the virtual adapter (0 = not configured); control worker only.
    configured_at: AtomicU64,
    /// MediaTek register requests were answered in place (logged once); control worker only.
    uhw_logged: AtomicBool,
    reset_requested: Mutex<Option<ResetRequested>>,
    /// Windows' HCI commands that arrived, and those the control worker got to (sent or cancelled).
    commands_arrived: AtomicI64,
    commands_run: AtomicI64,
    /// The proxy's latest voice link (any thread) with a serial, so a late start never revives one that ended.
    voice_wanted: Mutex<Option<(u64, VoiceLinkInfo)>>,
    voice_serial: AtomicU64,
    voice: Mutex<Option<VoiceCurrent>>,
    /// CVSD: the OUT stream's lead of silence goes with its first write.
    voice_lead_due: AtomicBool,
    voice_parse: Mutex<VoiceParse>,
    acl_timing: Mutex<AclTiming>,
}

/// How often the timing of Windows' ACL OUT packets is summed up, and what counts as late.
const ACL_SUMMARY_MS: u64 = 30_000;
/// Music comes every 10 to 30 ms while it plays.
const ACL_GAP_MS: u64 = 100;
const ACL_HELD_MS: u64 = 40;

/// Timing of Windows' ACL OUT packets, music included: gaps between them (Windows sent nothing, or
/// the reader did not run) and time spent here before the radio had them (buffers, the worker).
#[derive(Default)]
struct AclTiming {
    since: u64,
    last_arrival: u64,
    packets: u32,
    longest_gap: u64,
    gaps: u32,
    longest_held: u64,
    held: u32,
}

impl AclTiming {
    /// One packet that came at `arrived` and was written at `done`. Returns the line to log once a
    /// window of [`ACL_SUMMARY_MS`] ends, if it had a stream (100 packets or more) that was late.
    fn note(&mut self, arrived: u64, done: u64) -> Option<String> {
        if self.since == 0 {
            self.since = arrived;
        }
        if self.last_arrival != 0 {
            let gap = arrived.saturating_sub(self.last_arrival);
            self.longest_gap = self.longest_gap.max(gap);
            if gap > ACL_GAP_MS {
                self.gaps += 1;
            }
        }
        self.last_arrival = arrived;
        let held = done.saturating_sub(arrived);
        self.longest_held = self.longest_held.max(held);
        if held > ACL_HELD_MS {
            self.held += 1;
        }
        self.packets += 1;
        let elapsed = done.saturating_sub(self.since);
        if elapsed < ACL_SUMMARY_MS {
            return None;
        }
        let line = (self.packets >= 100 && self.gaps + self.held > 0).then(|| {
            format!(
                "Windows' ACL OUT in the last {} s: {} packets; gaps over {ACL_GAP_MS} ms {} (longest {} ms); held here over {ACL_HELD_MS} ms {} (longest {} ms)",
                elapsed / 1000,
                self.packets,
                self.gaps,
                self.longest_gap,
                self.held,
                self.longest_held
            )
        });
        *self = AclTiming { since: done, last_arrival: self.last_arrival, ..AclTiming::default() };
        line
    }
}

impl RadioLink {
    pub(crate) fn new(stream: TcpStream, device: Arc<dyn RadioDevice>, hci: Arc<HciProxy>, clock: Arc<dyn Clock>) -> io::Result<Arc<RadioLink>> {
        let writer = stream.try_clone()?;
        let (event_pipe, acl_in, acl_out) = find_hci_pipes(device.config_descriptor());
        log::info!(target: "radio", "HCI pipes: events 0x{event_pipe:02X}, ACL in 0x{acl_in:02X}, ACL out 0x{acl_out:02X}");
        Ok(Arc::new_cyclic(|weak| RadioLink {
            weak: weak.clone(),
            stream,
            writer: Mutex::new(writer),
            device,
            hci,
            clock,
            queues: Mutex::default(),
            workers: Mutex::default(),
            live: Mutex::default(),
            iso: Mutex::new(IsoState {
                open_failed: HashSet::new(),
                pipes: HashMap::new(),
                silence_packets: 0,
                silence: SilenceMaker::default(),
                voice_closed: false,
                voice_interface: 1,
            }),
            call_audio_ended: AtomicBool::new(false),
            windows_sends_out: AtomicBool::new(false),
            event_pipe,
            acl_in,
            acl_out,
            lost: AtomicBool::new(false),
            configured_at: AtomicU64::new(0),
            uhw_logged: AtomicBool::new(false),
            reset_requested: Mutex::new(None),
            commands_arrived: AtomicI64::new(0),
            commands_run: AtomicI64::new(0),
            voice_wanted: Mutex::new(None),
            voice_serial: AtomicU64::new(0),
            voice: Mutex::new(None),
            voice_lead_due: AtomicBool::new(false),
            voice_parse: Mutex::default(),
            acl_timing: Mutex::default(),
        }))
    }

    /// Windows' driver reset the virtual adapter, so the real one must be reset too. Called on
    /// the control pipe worker before the request is answered: it must return at once.
    pub(crate) fn set_reset_requested(&self, f: impl Fn() + Send + Sync + 'static) { *lock(&self.reset_requested) = Some(Arc::new(f)); }

    /// Set once a WinUSB transfer failed because the radio is gone.
    pub(crate) fn device_lost(&self) -> bool { self.lost.load(Ordering::SeqCst) }

    /// Ends the USB/IP connection; `run` then returns.
    pub(crate) fn dispose(&self) { usbip::close(&self.stream); }

    fn lock_iso(&self) -> IsoGuard<'_> { IsoGuard::new(lock(&self.iso)) }

    fn try_lock_iso(&self) -> Option<IsoGuard<'_>> {
        match self.iso.try_lock() {
            Ok(g) => Some(IsoGuard::new(g)),
            Err(std::sync::TryLockError::Poisoned(p)) => Some(IsoGuard::new(p.into_inner())),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Serves Windows' requests on the caller's thread until the device is detached, lost or disposed.
    pub(crate) fn run(self: &Arc<Self>) {
        // Every packet Windows sends, music included, is read here.
        let _audio = AudioThread::enter();
        self.hci.set_sender(Some(self.clone()));
        self.hci.set_command_sender(Some(self.clone()));
        let listener: Arc<dyn ProxyListener> = self.clone();
        self.hci.add_listener(listener.clone());
        if let Err(e) = self.serve() {
            log::info!(target: "radio", "USB/IP connection ended: {e}");
        }
        self.hci.remove_listener(&listener);
        self.hci.set_command_sender(None);
        self.hci.set_sender(None);
        self.stop();
    }

    fn serve(&self) -> io::Result<()> {
        let mut reader = &self.stream;
        let mut header = [0u8; 48];
        loop {
            reader.read_exact(&mut header)?;
            let cmd = u32_at(&header, 0);
            let seq = u32_at(&header, 4);
            let dir = u32_at(&header, 12);
            let ep = u32_at(&header, 16);
            if cmd == CMD_UNLINK {
                self.unlink(seq, u32_at(&header, 20))?;
                continue;
            }
            if cmd != CMD_SUBMIT {
                return Err(io::Error::other(format!("unknown USB/IP command {cmd}")));
            }
            let length = u32_at(&header, 24);
            let packets = u32_at(&header, 32);
            let mut data = vec![0u8; if dir == 0 { length as usize } else { 0 }];
            reader.read_exact(&mut data)?;
            let pipe = (ep as u8 & 0x7F) | if dir == 1 { 0x80 } else { 0 };
            if packets != NO_ISO && packets > 0 {
                let mut descriptors = vec![0u8; 16 * packets as usize];
                reader.read_exact(&mut descriptors)?;
                self.submit_iso(Arc::new(Urb {
                    seq,
                    pipe,
                    is_in: dir == 1,
                    length,
                    data,
                    iso_descriptors: Some(descriptors),
                    packets: packets as usize,
                    start_frame: u32_at(&header, 28),
                    ..Urb::default()
                }));
                continue;
            }
            let urb = if ep == 0 {
                // Control: data = 8-byte setup + OUT data.
                let mut with_setup = header[40..48].to_vec();
                with_setup.extend_from_slice(&data);
                let mut held = false;
                if header[40] == 0x20 {
                    self.hci.rewrite_command(&mut with_setup[8..]);
                    held = self.hci.on_command(&data);
                    self.commands_arrived.fetch_add(1, Ordering::SeqCst);
                }
                Urb { seq, pipe: 0, is_in: dir == 1, length, data: with_setup, held, ..Urb::default() }
            } else {
                Urb { seq, pipe, is_in: dir == 1, length, data, arrived_ms: self.clock.now_ms(), ..Urb::default() }
            };
            let urb = Arc::new(urb);
            lock(&self.live).insert(seq, urb.clone());
            if ep == 0 && header[40] == 0x01 && header[41] == 0x0B {
                // SET_INTERFACE runs here, before the iso URBs Windows sends right after it: queued behind
                // other control transfers it would come too late, and the first call audio URBs would
                // fail without bandwidth.
                self.execute(0, &urb)?;
                continue;
            }
            self.queue(urb.pipe).add(urb);
        }
    }

    fn send(&self, frame: &[u8]) -> io::Result<()> { lock(&self.writer).write_all(frame) }

    fn unlink(&self, seq: u32, victim: u32) -> io::Result<()> {
        let Some(u) = lock(&self.live).get(&victim).cloned() else {
            return self.send(&usbip::ret_unlink_frame(seq, 0));
        };
        if u.iso_descriptors.is_some() {
            u.cancelled.store(true, Ordering::SeqCst);
            {
                let iso = self.lock_iso();
                if let Some(ip) = iso.pipes.get(&u.pipe) {
                    ip.cancel(&u);
                }
            }
            return self.send(&usbip::ret_unlink_frame(seq, ECONNRESET));
        }
        let completed = lock(&u.completed);
        if *completed {
            // Its RET_SUBMIT already went out: nothing to unlink.
            return self.send(&usbip::ret_unlink_frame(seq, 0));
        }
        u.cancelled.store(true, Ordering::SeqCst);
        // Only while this transfer runs (completed is set before the pipe's next one starts).
        if u.running.load(Ordering::SeqCst)
            && u.pipe != 0
            && let Some(iface) = self.device.pipe_interface(u.pipe)
        {
            self.device.abort(iface, u.pipe);
        }
        self.send(&usbip::ret_unlink_frame(seq, ECONNRESET))
    }

    fn queue(&self, pipe: u8) -> Arc<UrbQueue> {
        let mut queues = lock(&self.queues);
        if let Some(q) = queues.get(&pipe) {
            return q.clone();
        }
        let q = Arc::new(UrbQueue::default());
        queues.insert(pipe, q.clone());
        let (done, finished) = mpsc::channel::<()>();
        let audio_path = pipe == self.event_pipe || pipe == self.acl_in || pipe == self.acl_out;
        let (link, worker_queue) = (self.weak.clone(), q.clone());
        let started = thread::Builder::new().name(format!("pipe {pipe:02X}")).spawn(move || {
            let _done = done;
            let _audio = audio_path.then(AudioThread::enter);
            if let Some(link) = link.upgrade() {
                link.work(pipe, &worker_queue);
            }
        });
        if started.is_ok() {
            lock(&self.workers).push(finished);
        }
        q
    }

    fn work(&self, pipe: u8, q: &UrbQueue) {
        let mut deferred: VecDeque<Arc<Urb>> = VecDeque::new();
        // Own packets deferred since the last log line: at most one line a minute.
        let mut deferrals = 0u64;
        let mut deferrals_since = self.clock.now_ms();
        loop {
            let u = match q.take((!deferred.is_empty()).then_some(Duration::from_millis(50))) {
                Taken::Urb(u) => u,
                Taken::TimedOut => {
                    self.flush_deferred(&mut deferred);
                    continue;
                }
                Taken::Completed => {
                    self.flush_deferred(&mut deferred);
                    return;
                }
            };
            if u.internal && pipe == 0 {
                self.execute_own_command(&u);
                continue;
            }
            if u.internal {
                // Ours wait without blocking Windows' packets: while Windows is mid-PDU on the link, while
                // the controller has no buffers, and behind earlier ones of ours.
                if !deferred.is_empty() || self.hci.must_defer(u.seq as u16) || !self.write_internal(&u) {
                    deferred.push_back(u);
                    deferrals += 1;
                    let elapsed = self.clock.now_ms().saturating_sub(deferrals_since);
                    if elapsed >= 60_000 {
                        log::info!(
                            target: "acl",
                            "{deferrals} own ACL packets deferred in the last {} s (Windows mid-PDU or no controller buffers)",
                            elapsed / 1000
                        );
                        deferrals = 0;
                        deferrals_since = self.clock.now_ms();
                    }
                }
                continue;
            }
            // Call audio setup waiting for the AirPods' mic to stop.
            while u.held && self.hci.call_audio_held() {
                thread::sleep(Duration::from_millis(20));
            }
            let command = pipe == 0 && u.data.len() > 8 && u.data[0] == 0x20;
            // One HCI command at a time: Windows' next one waits for our command's status.
            for _ in 0..100 {
                if !(command && self.hci.own_command_pending()) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if command {
                self.commands_run.fetch_add(1, Ordering::SeqCst);
            }
            if u.cancelled.load(Ordering::SeqCst) {
                lock(&self.live).remove(&u.seq);
                continue;
            }
            if self.execute(pipe, &u).is_err() {
                // The connection closed: the link is stopping.
                return;
            }
            if !deferred.is_empty() {
                self.flush_deferred(&mut deferred);
            }
        }
    }

    fn flush_deferred(&self, deferred: &mut VecDeque<Arc<Urb>>) {
        while let Some(u) = deferred.front() {
            let handle = u.seq as u16;
            if !self.hci.link_exists(handle) {
                deferred.pop_front();
                continue;
            }
            if self.hci.must_defer(handle) || !self.write_internal(u) {
                return;
            }
            deferred.pop_front();
        }
    }

    /// Writes one of our PDUs, all its fragments back to back. False when the controller has no
    /// buffers for it now (nothing written; tried again later); true when written, or dropped on a
    /// write error.
    fn write_internal(&self, u: &Urb) -> bool {
        let Some(iface) = self.device.pipe_interface(self.acl_out) else { return true };
        let fragments = u.fragments.as_deref().unwrap_or_default();
        if !self.hci.try_reserve_own(fragments) {
            return false;
        }
        for (i, fragment) in fragments.iter().enumerate() {
            let (error, got) = self.device.write(iface, self.acl_out, fragment);
            if error != 0 {
                // This one and the rest were reserved but not sent.
                for f in fragments[i..].iter().rev() {
                    self.hci.unreserve_out(f);
                }
                self.note_error(error);
                log::warn!(target: "radio", "own ACL packet not sent, Win32 error {error}");
                return true;
            }
            if fragment.len() >= 8 && u16::from_le_bytes([fragment[6], fragment[7]]) == 0x0001 {
                log::info!(target: "radio", "own signaling packet written: {} ({got} bytes)", hex(fragment));
            }
        }
        true
    }

    /// Waits (up to 1 s) for Windows' command at the controller to be answered, then sends ours;
    /// its events never reach Windows. One still queued behind ours is not waited for: Windows
    /// only sends it once its previous one was answered.
    fn execute_own_command(&self, u: &Urb) {
        for _ in 0..50 {
            let windows_waiting =
                self.hci.unanswered_ms() > 0 && self.commands_arrived.load(Ordering::SeqCst) == self.commands_run.load(Ordering::SeqCst);
            if !(windows_waiting || self.hci.own_command_pending()) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let opcode = u16::from_le_bytes([u.data[8], u.data[9]]);
        self.hci.own_command_sent(opcode);
        let setup = u64::from_le_bytes(u.data[..8].try_into().expect("8-byte setup"));
        let mut command = u.data[8..].to_vec();
        let (error, _) = self.device.control(setup, &mut command);
        if error != 0 {
            self.hci.own_command_failed(opcode);
            self.note_error(error);
            log::warn!(target: "radio", "own HCI command 0x{opcode:04X} not sent, Win32 error {error}");
        }
    }

    fn execute(&self, pipe: u8, u: &Arc<Urb>) -> io::Result<()> {
        u.running.store(true, Ordering::SeqCst);
        let mut c = Completion::status(0);
        if pipe == 0 {
            c = self.control(u);
            // Successful HCI commands are logged by the proxy.
            if u.data[0] != 0x20 || c.status != 0 {
                let data = if u.is_in && !c.data.is_empty() { format!(" {}", hex(&c.data[..c.data.len().min(64)])) } else { String::new() };
                let bytes = if u.is_in { c.data.len() as u32 } else { c.got };
                log::info!(target: "usb", "control {}: status {}, {bytes} bytes{data}", hex(&u.data[..8]), c.status);
            }
        } else if let Some(iface) = self.device.pipe_interface(pipe) {
            if u.is_in {
                c = self.read_in(pipe, iface, u);
            } else {
                let acl = pipe == self.acl_out;
                if acl && self.hci.filter_windows_acl(&u.data) {
                    // Held A2DP media or an AVDTP command answered by the proxy: completed as if sent.
                    c.got = u.data.len() as u32;
                } else if acl && !self.hci.reserve_out(&u.data, &|| u.cancelled.load(Ordering::SeqCst)) {
                    u.running.store(false, Ordering::SeqCst);
                    lock(&self.live).remove(&u.seq);
                    return Ok(());
                } else {
                    let (error, got) = self.device.write(iface, pipe, &u.data);
                    c.got = got;
                    if acl && error == 0 {
                        let line = lock(&self.acl_timing).note(u.arrived_ms, self.clock.now_ms());
                        if let Some(line) = line {
                            log::info!(target: "acl", "{line}");
                        }
                    }
                    if error != 0 {
                        if acl {
                            self.hci.unreserve_out(&u.data);
                        }
                        self.note_error(error);
                        c.status = usbip::errno(error);
                    }
                }
            }
        } else {
            c.status = EPIPE;
        }
        u.running.store(false, Ordering::SeqCst);
        // Completion and unlink exclude each other: a transfer cancelled first sends nothing and its
        // bytes go to the next one; a completed one is answered before any RET_UNLINK for it.
        let mut completed = lock(&u.completed);
        if u.cancelled.load(Ordering::SeqCst) {
            if c.taken {
                self.hci.put_back(pipe == self.event_pipe, c.data, c.ended);
            }
            lock(&self.live).remove(&u.seq);
            return Ok(()); // RET_UNLINK already sent, no RET_SUBMIT
        }
        *completed = true;
        // actual_length of an OUT transfer stays as the device reported it; only IN data may have been filtered.
        let (actual, data) = if u.is_in { (c.data.len() as u32, &c.data[..]) } else { (c.got, &[][..]) };
        let sent = self.send(&usbip::ret(u.seq, c.status, actual, data));
        lock(&self.live).remove(&u.seq);
        sent
    }

    /// Events and ACL data go through the proxy: Windows gets what it queued, and while nothing is
    /// queued (only our own traffic arrived) the device is read again, so Windows' request stays pending.
    fn read_in(&self, pipe: u8, iface: Interface, u: &Urb) -> Completion {
        let mut buffer = vec![0u8; u.length as usize];
        let events = pipe == self.event_pipe;
        let hci = events || pipe == self.acl_in;
        let mut read = if hci { vec![0u8; u.length as usize] } else { Vec::new() };
        loop {
            if hci {
                // A cancelled transfer takes nothing: what is queued stays for Windows' next one.
                if u.cancelled.load(Ordering::SeqCst) {
                    return Completion::status(ECONNRESET);
                }
                let (queued, ended) = self.hci.take(events, &mut buffer);
                if queued > 0 {
                    buffer.truncate(queued);
                    return Completion { status: 0, got: queued as u32, data: buffer, taken: true, ended };
                }
            }
            let target = if hci { &mut read } else { &mut buffer };
            let (error, got) = self.device.read(iface, pipe, target);
            if error != 0 {
                self.note_error(error);
                return Completion::status(usbip::errno(error));
            }
            let got = got as usize;
            if !hci {
                buffer.truncate(got);
                return Completion { status: 0, got: got as u32, data: buffer, taken: false, ended: false };
            }
            if events {
                // A transfer shorter than the read ends with a short packet: the controller's event ends there.
                self.hci.feed_events(&read[..got], got < read.len());
            } else {
                self.hci.feed_acl(&read[..got]);
            }
        }
    }

    fn note_error(&self, error: i32) {
        if WinUsbDevice::is_device_lost(error) && !self.lost.swap(true, Ordering::SeqCst) {
            log::warn!(target: "radio", "radio lost (Win32 error {error})");
            self.dispose();
        }
    }

    /// Standard requests that WinUSB owns are emulated; the rest go to the device.
    fn control(&self, u: &Urb) -> Completion {
        let sp = &u.data[..8];
        let rt = sp[0];
        let req = sp[1];
        let value = u16::from_le_bytes([sp[2], sp[3]]);
        let index = u16::from_le_bytes([sp[4], sp[5]]);
        if rt == 0x00 && req == 0x09 {
            // SET_CONFIGURATION: WinUSB already configured the device. Drivers may repeat it during setup
            // (Intel's ~0.1 s in); a later one means the driver reset the adapter, which usbip-win2 never
            // passes on, so the real chip is reset too. 0 (driver unloading) starts over.
            let now = self.clock.now_ms();
            let mut again = false;
            let configured_at = self.configured_at.load(Ordering::SeqCst);
            if value == 0 {
                self.configured_at.store(0, Ordering::SeqCst);
            } else if configured_at == 0 {
                self.configured_at.store(now, Ordering::SeqCst);
            } else {
                again = now.saturating_sub(configured_at) > SETUP_MS;
            }
            log::info!(target: "radio", "SET_CONFIGURATION {value}{}", if again { ": again, the driver reset the adapter" } else { "" });
            if again {
                let reset = lock(&self.reset_requested).clone();
                if let Some(reset) = reset {
                    reset();
                }
            }
            return Completion::status(0);
        }
        if rt == 0x01 && req == 0x0B {
            let ifn = usize::from(index & 0xFF);
            if ifn < self.device.interface_count() {
                self.close_iso(self.device.interface(ifn));
            }
            {
                let mut iso = self.lock_iso();
                // A new alternate setting: call audio may flow again, and open failures are worth one warning again.
                self.call_audio_ended.store(false, Ordering::SeqCst);
                iso.open_failed.clear();
                self.windows_sends_out.store(false, Ordering::SeqCst);
                iso.silence_packets = 0;
                iso.silence.reset();
            }
            let error = self.device.set_alternate(ifn, value as u8);
            let outcome = if error == 0 { "ok".to_owned() } else { format!("Win32 error {error}") };
            log::info!(target: "radio", "SET_INTERFACE {ifn} alt {value}: {outcome}");
            return Completion::status(if error == 0 { 0 } else { EPIPE });
        }
        if rt == 0x02 && req == 0x01 && value == 0 {
            // CLEAR_FEATURE(ENDPOINT_HALT)
            if let Some(iface) = self.device.pipe_interface(index as u8) {
                self.device.reset_pipe(iface, index as u8);
            }
            return Completion::status(0);
        }
        if rt == 0x80
            && req == 0x06
            && (value >> 8 == 1 || (value >> 8 == 2 && self.device.is_function()) || value == 0x0300 | u16::from(WinUsbDevice::SERIAL_INDEX))
        {
            // Device descriptor (with our serial index), a combined device's function configuration, our serial string.
            let d = match value >> 8 {
                1 => self.device.device_descriptor().to_vec(),
                2 => self.device.config_descriptor().to_vec(),
                _ => usbip::string_descriptor(self.device.serial()),
            };
            let part = d[..d.len().min(u.length as usize)].to_vec();
            return Completion { status: 0, got: part.len() as u32, data: part, taken: false, ended: false };
        }
        let mut setup = u64::from_le_bytes(sp.try_into().expect("8-byte setup"));
        let mut buffer = if u.is_in { vec![0u8; u.length as usize] } else { u.data[8..].to_vec() };
        if u.length == 4
            && rt == if u.is_in { 0xC2 } else { 0x42 }
            && req == if u.is_in { 0x01 } else { 0x02 }
            && self.device.pipe_interface(index as u8).is_none()
        {
            // MediaTek register read/write over the USB hardware path (address in wValue:wIndex), sent to
            // an endpoint that does not exist, which WinUSB refuses for most addresses: writes are
            // dropped, reads use the plain register read of the same address.
            if !self.uhw_logged.swap(true, Ordering::SeqCst) {
                log::info!(target: "radio", "MediaTek register requests: writes are dropped, reads use 0x63");
            }
            if !u.is_in {
                return Completion { status: 0, got: u.length, data: Vec::new(), taken: false, ended: false };
            }
            setup = (setup & !0xFFFF) | 0x63C0;
        }
        let (e, got) = self.device.control(setup, &mut buffer);
        if e != 0 && rt == 0x80 && req == 0x06 && value == 0x0300 {
            // An adapter without any strings has no language list either; ours (English) makes the serial readable.
            let part = usbip::ENGLISH_LANGUAGES[..(u.length as usize).min(4)].to_vec();
            return Completion { status: 0, got: part.len() as u32, data: part, taken: false, ended: false };
        }
        if e != 0 {
            self.note_error(e);
            log::warn!(target: "radio", "control rt=0x{rt:02X} req=0x{req:02X} v=0x{value:04X} i=0x{index:04X} failed, Win32 error {e}");
            return Completion::status(usbip::errno(e));
        }
        // GET_DESCRIPTOR(CONFIGURATION): clear bmAttributes bit 5 (remote wakeup). USB/IP cannot carry a
        // wake signal, so a device advertised as wake-capable gets selectively suspended and never resumes.
        if u.is_in && rt == 0x80 && req == 0x06 && value >> 8 == 2 && got >= 8 {
            buffer[7] &= !0x20;
        }
        let data = if u.is_in {
            buffer.truncate(got as usize);
            buffer
        } else {
            Vec::new()
        };
        Completion { status: 0, got, data, taken: false, ended: false }
    }

    fn iso_done(&self) -> IsoDone {
        let link = self.weak.clone();
        Arc::new(move |u, status, result| {
            if let Some(link) = link.upgrade() {
                link.ret_iso(u, status, result);
            }
        })
    }

    /// Under the iso lock throughout, so call audio's end and SET_INTERFACE never close a pipe
    /// while a URB goes into it.
    fn submit_iso(&self, u: Arc<Urb>) {
        lock(&self.live).insert(u.seq, u.clone());
        let mut iso = self.lock_iso();
        if !u.is_in && self.call_audio_ended.load(Ordering::SeqCst) {
            // No call audio link any more: what Windows still sends until it switches the interface goes
            // nowhere (the controller can fail on call audio data for a link it closed).
            let result = winusb::out_result(&u);
            self.ret_iso(u, 0, Some(result));
            return;
        }
        let Some(ip) = self.open_iso_pipe_locked(&mut iso, u.pipe) else {
            self.ret_iso(u, EPIPE, None);
            return;
        };
        if !u.is_in && !self.windows_sends_out.swap(true, Ordering::SeqCst) {
            let after = if iso.silence_packets > 0 { format!(" (after {} silence packets of ours)", iso.silence_packets) } else { String::new() };
            log::info!(target: "radio", "call audio: Windows sends outgoing audio{after}");
        }
        ip.submit(u);
    }

    /// The open pipe, else opened now; `None` when the interface's current setting has none or no
    /// bandwidth for it.
    fn open_iso_pipe_locked(&self, iso: &mut IsoState, pipe: u8) -> Option<Arc<dyn IsoChannel>> {
        if let Some(ip) = iso.pipes.get(&pipe) {
            return Some(ip.clone());
        }
        let iface = self.device.pipe_interface(pipe)?;
        match self.device.open_iso(iface, pipe, self.iso_done(), false) {
            Ok(ip) => {
                iso.pipes.insert(pipe, ip.clone());
                Some(ip)
            }
            Err(e) => {
                // Once per pipe and alternate setting: Windows keeps submitting until it selects one with bandwidth.
                if iso.open_failed.insert(pipe) {
                    log::warn!(target: "radio", "iso pipe 0x{pipe:02X} open failed: {e}");
                }
                None
            }
        }
    }

    /// While a call audio link is up and Windows sends nothing out (only recording, nothing
    /// playing), the AirPods hang up after ~3 s. Each SCO packet that comes in is answered with a
    /// silent one of the same size until Windows sends.
    fn feed_silence(&self, in_urb: &Urb, result: &IsoResult) {
        if self.windows_sends_out.load(Ordering::SeqCst) {
            return;
        }
        let Some(mut iso) = self.try_lock_iso() else { return };
        if self.windows_sends_out.load(Ordering::SeqCst) || self.call_audio_ended.load(Ordering::SeqCst) {
            return;
        }
        let (silence, count) = iso.silence.feed(result, in_urb.packets);
        if count == 0 {
            return;
        }
        let out_pipe = in_urb.pipe & 0x7F;
        let Some(ip) = self.open_iso_pipe_locked(&mut iso, out_pipe) else { return };
        if iso.silence_packets == 0 {
            log::info!(target: "radio", "call audio: Windows sends nothing out, sending silence until it does");
        }
        iso.silence_packets += count as i64;
        ip.submit(Arc::new(Urb { pipe: out_pipe, is_in: false, internal: true, data: silence, packets: count, ..Urb::default() }));
    }

    fn ret_iso(&self, u: Arc<Urb>, status: i32, result: Option<IsoResult>) {
        if u.internal {
            if u.is_in {
                self.on_voice_iso(&u, status, result.as_ref());
            }
            return;
        }
        lock(&self.live).remove(&u.seq);
        if u.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let descriptors = u.iso_descriptors.as_deref().unwrap_or_default();
        // A failed send means the connection is ending; the URB loop reports it.
        let _ = self.send(&usbip::ret_iso(u.seq, status, u.start_frame, descriptors, u.packets, u.is_in, result.as_ref()));
        if u.is_in
            && status == 0
            && let Some(r) = &result
        {
            self.feed_silence(&u, r);
        }
    }

    /// Closes the iso pipes of one interface before its alternate setting changes (their buffers
    /// belong to the old setting).
    fn close_iso(&self, iface: Interface) {
        let mut iso = self.lock_iso();
        let closing: Vec<u8> = iso.pipes.iter().filter(|(_, ip)| ip.interface() == iface).map(|(&p, _)| p).collect();
        for pipe in closing {
            if let Some(ip) = iso.pipes.remove(&pipe) {
                ip.close();
            }
        }
    }

    /// Stops outgoing call audio at once and drops what was queued, as Linux btusb does when no
    /// SCO link is left. The work runs off the proxy's lock.
    fn on_call_audio_ended(&self) {
        self.call_audio_ended.store(true, Ordering::SeqCst);
        let link = self.weak.clone();
        thread::spawn(move || {
            let Some(link) = link.upgrade() else { return };
            {
                let mut iso = link.lock_iso();
                let outgoing: Vec<u8> = iso.pipes.keys().copied().filter(|p| p & 0x80 == 0).collect();
                for pipe in outgoing {
                    if let Some(ip) = iso.pipes.remove(&pipe) {
                        ip.close();
                    }
                }
            }
            log::info!(target: "radio", "call audio ended: outgoing call audio stopped until Windows switches the interface");
        });
    }

    /// Threads may run out of order: each applies the latest wanted link, so a late start never
    /// revives one that ended.
    fn on_voice_link_changed(&self, info: Option<VoiceLinkInfo>) {
        let serial = self.voice_serial.fetch_add(1, Ordering::SeqCst) + 1;
        *lock(&self.voice_wanted) = info.map(|i| (serial, i));
        let link = self.weak.clone();
        thread::spawn(move || {
            if let Some(link) = link.upgrade() {
                link.apply_voice_link();
            }
        });
    }

    fn current_voice_id(&self) -> Option<u64> { lock(&self.voice).as_ref().map(|v| v.id) }

    fn apply_voice_link(&self) {
        let wanted;
        let old;
        {
            let iso = self.lock_iso();
            wanted = *lock(&self.voice_wanted);
            if iso.voice_closed || wanted.map(|w| w.0) == self.current_voice_id() {
                return;
            }
            old = lock(&self.voice).take();
        }
        // Closed outside the lock: their completer may wait for the proxy's lock, whose holder may wait for this one.
        if let Some(v) = old {
            v.input.close();
            v.output.close();
        }
        let mut iso = self.lock_iso();
        if iso.voice_closed || lock(&self.voice).is_some() {
            return;
        }
        let latest = *lock(&self.voice_wanted);
        match wanted {
            Some((id, info)) if latest.map(|l| l.0) == Some(id) => self.start_voice_locked(&mut iso, id, info),
            _ => {
                let index = iso.voice_interface;
                self.device.set_alternate(index, 0);
                let p = lock(&self.voice_parse);
                let status: Vec<String> = p.status.iter().map(i64::to_string).collect();
                log::info!(target: "radio", "voice link stopped: interface {index} alt 0; {} bytes in, SCO packets by status {}", p.bytes, status.join("/"));
            }
        }
    }

    fn start_voice_locked(&self, iso: &mut IsoState, id: u64, info: VoiceLinkInfo) {
        let index = self.call_audio_interface();
        if index >= self.device.interface_count() {
            log::warn!(target: "radio", "voice link: the adapter has no call audio interface");
            return;
        }
        iso.voice_interface = index;
        let iface = self.device.interface(index);
        // Windows' pipes of the interface (the lock is held, and not reentrant: closed here).
        let closing: Vec<u8> = iso.pipes.iter().filter(|(_, ip)| ip.interface() == iface).map(|(&p, _)| p).collect();
        for pipe in closing {
            if let Some(ip) = iso.pipes.remove(&pipe) {
                ip.close();
            }
        }
        // Transparent data as Windows streams mSBC (alt 6, else 1); 16-bit PCM for one CVSD link: alt 2.
        let mut alt = if info.transparent { 6 } else { 2 };
        let mut error = self.device.set_alternate(index, alt);
        // Right after a previous voice link WinUSB may still report the interface busy for a moment.
        for _ in 0..10 {
            if error != 170 {
                break;
            }
            thread::sleep(Duration::from_millis(200));
            error = self.device.set_alternate(index, alt);
        }
        if error != 0 && info.transparent {
            alt = 1;
            error = self.device.set_alternate(index, alt);
        }
        let (in_pipe, out_pipe) = if error == 0 { self.device.iso_pipes(index) } else { (0, 0) };
        if in_pipe == 0 || out_pipe == 0 {
            log::warn!(target: "radio", "voice link: interface {index} alt {alt} not usable (Win32 error {error})");
            if error == 0 {
                self.device.set_alternate(index, 0);
            }
            return;
        }
        let pipes = self
            .device
            .open_iso(iface, in_pipe, self.iso_done(), false)
            .and_then(|input| Ok((input.clone(), self.device.open_iso(iface, out_pipe, self.iso_done(), !info.transparent).inspect_err(|_| input.close())?)));
        let (input, output) = match pipes {
            Ok(p) => p,
            Err(e) => {
                log::warn!(target: "radio", "voice link: iso pipes not opened: {e}");
                self.device.set_alternate(index, 0);
                return;
            }
        };
        *lock(&self.voice) = Some(VoiceCurrent { id, info, input: input.clone(), output });
        {
            let mut p = lock(&self.voice_parse);
            p.drop_packet();
            p.failures = 0;
            p.status = [0; 4];
            p.bytes = 0;
        }
        self.voice_lead_due.store(!info.transparent, Ordering::SeqCst);
        log::info!(target: "radio", "voice link 0x{:03X}: interface {index} alt {alt}, pipes 0x{in_pipe:02X}/0x{out_pipe:02X}", info.handle);
        let (urbs, frames) = if info.transparent { (TRANSPARENT_URBS, TRANSPARENT_FRAMES) } else { (CVSD_URBS, CVSD_FRAMES) };
        for _ in 0..urbs {
            input.submit(Arc::new(Urb { pipe: in_pipe, is_in: true, internal: true, packets: frames, ..Urb::default() }));
        }
    }

    /// Call audio is the interface after the HCI one: 1, or 3 on Apple adapters with keyboard and mouse first.
    fn call_audio_interface(&self) -> usize {
        if let Some(hci) = self.device.pipe_interface(self.acl_in) {
            for i in 0..self.device.interface_count() {
                if self.device.interface(i) == hci {
                    return i + 1;
                }
            }
        }
        1
    }

    /// Our IN URB completed: its SCO payloads go to the proxy, one OUT packet per SCO packet in goes
    /// out, and the URB is resubmitted (also after a failure, unless they keep failing).
    fn on_voice_iso(&self, u: &Urb, status: i32, result: Option<&IsoResult>) {
        let Some(voice) = lock(&self.voice).clone() else { return };
        if status == ECONNRESET {
            return;
        }
        let info = voice.info;
        let mut downlink = Vec::new();
        let mut count = 0;
        let uplink = {
            let mut p = lock(&self.voice_parse);
            match result {
                Some(r) if status == 0 => {
                    p.failures = 0;
                    p.feed(r, u.packets, info.handle, |remaining| {
                        // Transparent data goes out in the link's packets; 16-bit PCM (CVSD) in the controller's own size.
                        let payload = self.hci.take_voice_out(if info.transparent { usize::from(info.tx_length) } else { remaining });
                        downlink.extend_from_slice(&info.handle.to_le_bytes());
                        downlink.push(payload.len() as u8);
                        downlink.extend_from_slice(&payload);
                        count += 1;
                    })
                }
                _ => {
                    p.drop_packet();
                    p.failures += 1;
                    if p.failures >= MAX_VOICE_FAILURES {
                        if p.failures == MAX_VOICE_FAILURES {
                            log::warn!(target: "radio", "voice link: {MAX_VOICE_FAILURES} IN transfers failed in a row, the voice stream stops");
                        }
                        return;
                    }
                    Vec::new()
                }
            }
        };
        if !uplink.is_empty() {
            self.hci.on_voice_in(info.handle, &uplink);
        }
        // Stopping the voice link holds the lock while it closes the pipes and waits for this thread:
        // give up once the link is gone. A submit that failed at once completes on the thread that
        // holds the lock already.
        let _guard = if ISO_HELD.get() {
            None
        } else {
            loop {
                if let Some(g) = self.try_lock_iso() {
                    break Some(g);
                }
                if self.current_voice_id() != Some(voice.id) {
                    return;
                }
                thread::sleep(Duration::from_millis(1));
            }
        };
        let Some(current) = lock(&self.voice).clone().filter(|v| v.id == voice.id) else { return };
        if count > 0 {
            if self.voice_lead_due.swap(false, Ordering::SeqCst) {
                downlink.splice(0..0, cvsd_lead(info.handle));
                count += CVSD_LEAD_PACKETS;
            }
            current.output.submit(Arc::new(Urb { pipe: u.pipe & 0x7F, is_in: false, internal: true, data: downlink, packets: count, ..Urb::default() }));
        }
        current.input.submit(Arc::new(Urb { pipe: u.pipe, is_in: true, internal: true, packets: u.packets, ..Urb::default() }));
    }

    fn stop(&self) {
        self.dispose();
        {
            let mut iso = self.lock_iso();
            iso.voice_closed = true;
            if let Some(v) = lock(&self.voice).take() {
                v.input.close();
                v.output.close();
            }
            for (_, ip) in iso.pipes.drain() {
                ip.close();
            }
        }
        // Give back the isochronous (SCO) bandwidth a call reserved: alternate setting 0, as Linux btusb does.
        for i in 1..self.device.interface_count() {
            self.device.set_alternate(i, 0);
        }
        let queues: Vec<(u8, Arc<UrbQueue>)> = lock(&self.queues).iter().map(|(&p, q)| (p, q.clone())).collect();
        for (_, q) in &queues {
            q.complete_adding();
        }
        // Blocked reads end once their pipes are aborted.
        for (pipe, _) in &queues {
            if *pipe != 0
                && let Some(iface) = self.device.pipe_interface(*pipe)
            {
                self.device.abort(iface, *pipe);
            }
        }
        let workers = std::mem::take(&mut *lock(&self.workers));
        for finished in workers {
            let _ = finished.recv_timeout(Duration::from_millis(2000));
        }
    }
}

impl AclSender for RadioLink {
    /// The service's own ACL packets join Windows' on the ACL OUT pipe, in order.
    fn send_acl(&self, handle: u16, fragments: Vec<Vec<u8>>) {
        let urb = Urb { seq: u32::from(handle), pipe: self.acl_out, internal: true, fragments: Some(fragments), ..Urb::default() };
        self.queue(self.acl_out).add(Arc::new(urb));
    }
}

impl CommandSender for RadioLink {
    /// The service's own HCI command (opcode, length, parameters) goes through the control pipe
    /// worker, between Windows'.
    fn send_command(&self, command: Vec<u8>) {
        let mut data = vec![0u8; 8];
        data[0] = 0x20;
        data[6..8].copy_from_slice(&(command.len() as u16).to_le_bytes());
        let length = command.len() as u32;
        data.extend_from_slice(&command);
        self.queue(0).add(Arc::new(Urb { pipe: 0, internal: true, data, length, ..Urb::default() }));
    }
}

impl ProxyListener for RadioLink {
    fn call_audio_started(&self) {
        // A call audio link came up: its outgoing audio flows again even if Windows keeps the interface's setting.
        self.call_audio_ended.store(false, Ordering::SeqCst);
    }

    fn call_audio_ended(&self) { self.on_call_audio_ended(); }

    fn voice_link_changed(&self, info: Option<VoiceLinkInfo>) { self.on_voice_link_changed(info); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hci::proxy::testing::{FakeClock, acl, event};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    /// Interface 0: HCI (0x81 interrupt IN, 0x82 bulk IN, 0x02 bulk OUT); interface 1: call audio
    /// (alt 0 without endpoints, alt 1 with 0x83/0x03 iso).
    fn config() -> Vec<u8> {
        let mut c = vec![9, 2, 0, 0, 2, 1, 0, 0xE0, 50];
        c.extend_from_slice(&[9, 4, 0, 0, 3, 0xE0, 1, 1, 0]);
        c.extend_from_slice(&[7, 5, 0x81, 3, 16, 0, 1]);
        c.extend_from_slice(&[7, 5, 0x82, 2, 64, 0, 0]);
        c.extend_from_slice(&[7, 5, 0x02, 2, 64, 0, 0]);
        c.extend_from_slice(&[9, 4, 1, 0, 0, 0xE0, 1, 1, 0]);
        c.extend_from_slice(&[9, 4, 1, 1, 2, 0xE0, 1, 1, 0]);
        c.extend_from_slice(&[7, 5, 0x83, 1, 9, 0, 1]);
        c.extend_from_slice(&[7, 5, 0x03, 1, 9, 0, 1]);
        let total = c.len() as u16;
        c[2..4].copy_from_slice(&total.to_le_bytes());
        c
    }

    #[derive(Default)]
    struct FakeIso {
        iface: usize,
        submitted: Mutex<Vec<Arc<Urb>>>,
        closed: AtomicBool,
    }

    impl IsoChannel for FakeIso {
        fn interface(&self) -> Interface { Interface::fake(self.iface) }
        fn submit(&self, u: Arc<Urb>) { self.submitted.lock().unwrap().push(u); }
        fn cancel(&self, _: &Urb) {}
        fn close(&self) { self.closed.store(true, Ordering::SeqCst); }
    }

    /// Control IN answers by request (rt, req): data, or a Win32 error.
    type Answers = HashMap<(u8, u8), Result<Vec<u8>, i32>>;
    /// An opened iso pipe: its endpoint, whether it streams continuously, the fake and its done callback.
    type OpenedIso = (u8, bool, Arc<FakeIso>, IsoDone);

    /// A radio whose IN pipes return what the test queued (blocking until then), and that records
    /// everything written to it.
    struct FakeRadio {
        config: Vec<u8>,
        reads: Mutex<HashMap<u8, VecDeque<Vec<u8>>>>,
        readable: Condvar,
        aborted: Mutex<HashSet<u8>>,
        writes: Mutex<Vec<(u8, Vec<u8>)>>,
        controls: Mutex<Vec<(u64, Vec<u8>)>>,
        answers: Mutex<Answers>,
        write_error: Mutex<i32>,
        alternates: Mutex<Vec<(usize, u8)>>,
        alt: Mutex<HashMap<usize, u8>>,
        isos: Mutex<Vec<OpenedIso>>,
    }

    impl FakeRadio {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                config: config(),
                reads: Mutex::default(),
                readable: Condvar::new(),
                aborted: Mutex::default(),
                writes: Mutex::default(),
                controls: Mutex::default(),
                answers: Mutex::default(),
                write_error: Mutex::new(0),
                alternates: Mutex::default(),
                alt: Mutex::default(),
                isos: Mutex::default(),
            })
        }

        fn queue_read(&self, pipe: u8, data: &[u8]) {
            self.reads.lock().unwrap().entry(pipe).or_default().push_back(data.to_vec());
            self.readable.notify_all();
        }

        fn writes(&self) -> Vec<(u8, Vec<u8>)> { self.writes.lock().unwrap().clone() }

        fn iso(&self, pipe: u8) -> Option<(Arc<FakeIso>, IsoDone)> {
            self.isos.lock().unwrap().iter().rev().find(|i| i.0 == pipe).map(|i| (i.2.clone(), i.3.clone()))
        }
    }

    impl RadioDevice for FakeRadio {
        fn device_descriptor(&self) -> &[u8] { &[18, 1, 0x00, 0x02, 0xE0, 1, 1, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 1, 2, 0xE0, 1] }
        fn config_descriptor(&self) -> &[u8] { &self.config }
        fn serial(&self) -> &str { "WPODS0123456789ABCDEF" }
        fn is_function(&self) -> bool { false }
        fn interface_count(&self) -> usize { 2 }
        fn interface(&self, index: usize) -> Interface { Interface::fake(index + 1) }
        fn pipe_interface(&self, pipe: u8) -> Option<Interface> {
            match pipe {
                0x81 | 0x82 | 0x02 => Some(Interface::fake(1)),
                0x83 | 0x03 if self.alt.lock().unwrap().get(&1).copied().unwrap_or(0) != 0 => Some(Interface::fake(2)),
                _ => None,
            }
        }
        fn control(&self, setup: u64, buffer: &mut [u8]) -> (i32, u32) {
            self.controls.lock().unwrap().push((setup, buffer.to_vec()));
            let b = setup.to_le_bytes();
            if b[0] & 0x80 == 0 {
                return (0, buffer.len() as u32);
            }
            match self.answers.lock().unwrap().get(&(b[0], b[1])) {
                Some(Ok(d)) => {
                    let n = d.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&d[..n]);
                    (0, n as u32)
                }
                Some(Err(e)) => (*e, 0),
                None => (31, 0),
            }
        }
        fn read(&self, _: Interface, pipe: u8, buffer: &mut [u8]) -> (i32, u32) {
            let mut reads = self.reads.lock().unwrap();
            loop {
                if self.aborted.lock().unwrap().remove(&pipe) {
                    return (995, 0);
                }
                if let Some(d) = reads.get_mut(&pipe).and_then(VecDeque::pop_front) {
                    if d.is_empty() {
                        return (433, 0); // device gone
                    }
                    let n = d.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&d[..n]);
                    return (0, n as u32);
                }
                reads = self.readable.wait_timeout(reads, Duration::from_millis(20)).unwrap().0;
            }
        }
        fn write(&self, _: Interface, pipe: u8, data: &[u8]) -> (i32, u32) {
            let error = *self.write_error.lock().unwrap();
            if error != 0 {
                return (error, 0);
            }
            self.writes.lock().unwrap().push((pipe, data.to_vec()));
            (0, data.len() as u32)
        }
        fn abort(&self, _: Interface, pipe: u8) {
            self.aborted.lock().unwrap().insert(pipe);
            self.readable.notify_all();
        }
        fn reset_pipe(&self, _: Interface, _: u8) {}
        fn set_alternate(&self, index: usize, alt: u8) -> i32 {
            self.alternates.lock().unwrap().push((index, alt));
            if index == 1 && alt > 2 {
                return 31; // only alt 1 and 2 exist
            }
            self.alt.lock().unwrap().insert(index, alt);
            0
        }
        fn iso_pipes(&self, index: usize) -> (u8, u8) {
            if index == 1 && self.alt.lock().unwrap().get(&1).copied().unwrap_or(0) != 0 { (0x83, 0x03) } else { (0, 0) }
        }
        fn open_iso(&self, iface: Interface, pipe: u8, done: IsoDone, continuous_out: bool) -> io::Result<Arc<dyn IsoChannel>> {
            let iso = Arc::new(FakeIso { iface: if iface == Interface::fake(2) { 2 } else { 1 }, ..FakeIso::default() });
            self.isos.lock().unwrap().push((pipe, continuous_out, iso.clone(), done));
            Ok(iso)
        }
    }

    struct Rig {
        radio: Arc<FakeRadio>,
        hci: Arc<HciProxy>,
        clock: Arc<FakeClock>,
        link: Arc<RadioLink>,
        host: TcpStream,
        running: Option<thread::JoinHandle<()>>,
    }

    #[test]
    fn acl_timing_sums_up_streams_only() {
        let mut t = AclTiming::default();
        // 20 ms apart, written 1 ms later; one 150 ms gap and one packet held 60 ms.
        let mut now = 1_000;
        let mut line = None;
        for i in 0..1600u64 {
            now += if i == 500 { 150 } else { 20 };
            let held = if i == 700 { 60 } else { 1 };
            if let Some(l) = t.note(now, now + held) {
                line = Some(l);
                break;
            }
        }
        let line = line.expect("a summary after 30 s");
        assert!(line.contains("gaps over 100 ms 1 (longest 150 ms)"), "{line}");
        assert!(line.contains("held here over 40 ms 1 (longest 60 ms)"), "{line}");
        // A window with only a few packets logs nothing, nor one that was on time.
        assert_eq!(t.note(now + 31_000, now + 31_001), None);
        let mut now = now + 31_001;
        for _ in 0..1600 {
            now += 20;
            assert_eq!(t.note(now, now + 1), None);
        }
    }

    impl Rig {
        fn new() -> Rig {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let host = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            host.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (server, _) = listener.accept().unwrap();
            let radio = FakeRadio::new();
            let clock = Arc::new(FakeClock(AtomicU64::new(10_000_000)));
            let hci = HciProxy::with_clock(clock.clone());
            let link = RadioLink::new(server, radio.clone(), hci.clone(), clock.clone()).unwrap();
            let running = {
                let link = link.clone();
                Some(thread::spawn(move || link.run()))
            };
            Rig { radio, hci, clock, link, host, running }
        }

        fn submit(&mut self, seq: u32, dir: u32, ep: u32, length: u32, setup: [u8; 8], out: &[u8]) {
            let mut h = vec![0u8; 48];
            usbip::put_u32(&mut h, 0, CMD_SUBMIT);
            usbip::put_u32(&mut h, 4, seq);
            usbip::put_u32(&mut h, 12, dir);
            usbip::put_u32(&mut h, 16, ep);
            usbip::put_u32(&mut h, 24, length);
            usbip::put_u32(&mut h, 32, NO_ISO);
            h[40..48].copy_from_slice(&setup);
            h.extend_from_slice(out);
            self.host.write_all(&h).unwrap();
        }

        fn unlink(&mut self, seq: u32, victim: u32) {
            let mut h = vec![0u8; 48];
            usbip::put_u32(&mut h, 0, CMD_UNLINK);
            usbip::put_u32(&mut h, 4, seq);
            usbip::put_u32(&mut h, 20, victim);
            self.host.write_all(&h).unwrap();
        }

        /// The next RET_SUBMIT (with IN data, then iso descriptors) or RET_UNLINK: (command, seq, status, data).
        fn ret(&mut self) -> (u32, u32, i32, Vec<u8>) { self.ret_carrying(true) }

        /// The next RET_SUBMIT of an OUT transfer: no data, only iso descriptors if any.
        fn ret_out(&mut self) -> (u32, u32, i32, Vec<u8>) { self.ret_carrying(false) }

        fn ret_carrying(&mut self, data_in: bool) -> (u32, u32, i32, Vec<u8>) {
            let mut h = [0u8; 48];
            self.host.read_exact(&mut h).unwrap();
            let mut data = Vec::new();
            if u32_at(&h, 0) == usbip::RET_SUBMIT {
                let packets = u32_at(&h, 32);
                let extra = if packets == NO_ISO { 0 } else { 16 * packets as usize };
                let payload = if data_in { u32_at(&h, 24) as usize } else { 0 };
                data = vec![0u8; payload + extra];
                self.host.read_exact(&mut data).unwrap();
            }
            (u32_at(&h, 0), u32_at(&h, 4), u32_at(&h, 20) as i32, data)
        }

        fn end(&mut self) {
            self.link.dispose();
            if let Some(r) = self.running.take() {
                r.join().unwrap();
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) { self.end(); }
    }

    fn setup(rt: u8, req: u8, value: u16, index: u16, length: u16) -> [u8; 8] {
        let mut s = [rt, req, 0, 0, 0, 0, 0, 0];
        s[2..4].copy_from_slice(&value.to_le_bytes());
        s[4..6].copy_from_slice(&index.to_le_bytes());
        s[6..8].copy_from_slice(&length.to_le_bytes());
        s
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(5), "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn hci_pipes_from_the_configuration() {
        assert_eq!(find_hci_pipes(&config()), (0x81, 0x82, 0x02));
        // Apple: keyboard and mouse first (interrupt IN only), HCI as interface 2.
        let mut c = vec![9, 2, 0, 0, 3, 1, 0, 0xE0, 50];
        c.extend_from_slice(&[9, 4, 0, 0, 1, 3, 1, 1, 0, 7, 5, 0x83, 3, 8, 0, 1]);
        c.extend_from_slice(&[9, 4, 1, 0, 1, 3, 1, 2, 0, 7, 5, 0x84, 3, 8, 0, 1]);
        c.extend_from_slice(&[9, 4, 2, 0, 3, 0xE0, 1, 1, 0, 7, 5, 0x85, 3, 16, 0, 1, 7, 5, 0x86, 2, 64, 0, 0, 7, 5, 0x06, 2, 64, 0, 0]);
        assert_eq!(find_hci_pipes(&c), (0x85, 0x86, 0x06));
        // Endpoints of a non-default alternate setting do not count; nothing usable: the usual pipes.
        let c = [9, 2, 0, 0, 1, 1, 0, 0xE0, 50, 9, 4, 0, 1, 2, 0xE0, 1, 1, 0, 7, 5, 0x89, 3, 16, 0, 1, 7, 5, 0x8A, 2, 64, 0, 0];
        assert_eq!(find_hci_pipes(&c), (0x81, 0x82, 0x02));
        assert_eq!(find_hci_pipes(&[]), (0x81, 0x82, 0x02));
    }

    #[test]
    fn silence_answers_each_sco_packet() {
        let mut m = SilenceMaker::default();
        // Two packets of 24-byte CVSD (handle 0x0B, flags in the high nibble), the second split across iso packets.
        let mut data = vec![0x0B, 0x20, 24];
        data.extend_from_slice(&[7; 24]);
        data.extend_from_slice(&[0x0B, 0x20, 24]);
        data.extend_from_slice(&[7; 10]);
        let first = data.len();
        data.extend_from_slice(&[7; 14]);
        let r = IsoResult { offsets: vec![0, first as i32], actual: vec![first as i32, 14], status: vec![0, 0], data };
        let (silence, count) = m.feed(&r, 2);
        assert_eq!(count, 2);
        assert_eq!(silence.len(), 2 * 27);
        assert_eq!(silence[..3], [0x0B, 0x00, 24]);
        assert!(silence[3..27].iter().all(|&b| b == 0));
        // A failed packet is skipped; mSBC (H2 header) is answered with mSBC silence and the next sequence.
        let mut data = vec![0x0B, 0x00, 60, 0x01, 0x08, 0xAD];
        data.resize(63, 0);
        let r = IsoResult { offsets: vec![0, 0], actual: vec![63, 63], status: vec![0, -71], data };
        let (silence, count) = m.feed(&r, 2);
        assert_eq!(count, 1);
        assert_eq!(silence[3..5], [0x01, 0x08]);
        assert_eq!(silence[5..62], MSBC_SILENCE);
        let (silence, _) = m.feed(&r, 1);
        assert_eq!(silence[4], 0x38);
        let mut sequence = 3;
        assert_eq!(silence_payload(60, &[0x01, 0x08, 0xAD], &mut sequence)[1], 0xF8);
        assert_eq!(sequence, 0);
        assert!(silence_payload(58, &[0x01, 0x08, 0xAD], &mut sequence).iter().all(|&b| b == 0));
    }

    #[test]
    fn voice_parse_splits_payloads_and_counts_status() {
        let mut p = VoiceParse::default();
        let mut data = vec![0x05, 0x01, 4, 1, 2, 3, 4, 0x05, 0x31, 2, 9];
        let split = data.len();
        data.extend_from_slice(&[8]);
        let r = IsoResult { offsets: vec![0, split as i32], actual: vec![split as i32, 1], status: vec![0, 0], data };
        let mut headers = Vec::new();
        assert_eq!(p.feed(&r, 2, 0x105, |n| headers.push(n)), [1, 2, 3, 4, 9, 8]);
        assert_eq!(headers, [4, 2]);
        assert_eq!((p.status, p.bytes), ([1, 0, 0, 1], 6));
        // Another handle: the rest of the frame is skipped.
        let r = IsoResult { offsets: vec![0, 6], actual: vec![6, 5], status: vec![0, 0], data: vec![0x06, 0x01, 1, 1, 0, 0, 0x05, 0x01, 2, 5, 6] };
        assert_eq!(p.feed(&r, 2, 0x105, |_| {}), [5, 6]);
        // A failed packet drops the one being parsed.
        let r = IsoResult { offsets: vec![0, 0, 4], actual: vec![4, 0, 3], status: vec![0, -18, 0], data: vec![0x05, 0x01, 3, 1, 0x05, 0x01, 0] };
        assert!(p.feed(&r, 3, 0x105, |_| {}).is_empty());
        assert_eq!(p.remaining, 0);
        let lead = cvsd_lead(0x105);
        assert_eq!(lead.len(), 4 * 51);
        assert_eq!(lead[51..54], [0x05, 0x01, 48]);
    }

    #[test]
    fn events_and_acl_go_through_the_proxy() {
        let mut rig = Rig::new();
        // HCI_Reset from Windows: to the radio's control pipe, as a class request.
        rig.submit(1, 0, 0, 3, setup(0x20, 0, 0, 0, 3), &[0x03, 0x0C, 0x00]);
        let (cmd, seq, status, _) = rig.ret_out();
        assert_eq!((cmd, seq, status), (usbip::RET_SUBMIT, 1, 0));
        let (s, data) = rig.radio.controls.lock().unwrap()[0].clone();
        assert_eq!((s.to_le_bytes()[0], data), (0x20, vec![0x03, 0x0C, 0x00]));
        // Its Command Complete arrives on the interrupt pipe and goes to Windows' event request.
        rig.submit(2, 1, 1, 16, [0; 8], &[]);
        rig.radio.queue_read(0x81, &event(0x0E, &[0x01, 0x03, 0x0C, 0x00]));
        let (_, seq, status, data) = rig.ret();
        assert_eq!((seq, status, data), (2, 0, event(0x0E, &[0x01, 0x03, 0x0C, 0x00])));
        // ACL from Windows goes to the bulk OUT pipe; ACL from the controller comes back on bulk IN.
        let packet = acl(0x0040, 0b10, &[4, 0, 0x40, 0, 1, 2, 3, 4]);
        rig.submit(3, 0, 2, packet.len() as u32, [0; 8], &packet);
        let (_, seq, status, _) = rig.ret_out();
        assert_eq!((seq, status), (3, 0));
        assert_eq!(rig.radio.writes(), [(0x02, packet.clone())]);
        rig.submit(4, 1, 2, 1024, [0; 8], &[]);
        rig.radio.queue_read(0x82, &packet);
        let (_, seq, _, data) = rig.ret();
        assert_eq!((seq, data), (4, packet));
        // A pipe the device does not have stalls.
        rig.submit(5, 1, 4, 64, [0; 8], &[]);
        let (_, seq, status, _) = rig.ret();
        assert_eq!((seq, status), (5, EPIPE));
        rig.end();
    }

    #[test]
    fn unlink_cancels_a_pending_read_and_keeps_its_data() {
        let mut rig = Rig::new();
        rig.submit(1, 1, 1, 16, [0; 8], &[]);
        wait_for("the event read", || rig.link.live.lock().unwrap().get(&1).is_some_and(|u| u.running.load(Ordering::SeqCst)));
        rig.unlink(2, 1);
        let (cmd, seq, status, _) = rig.ret();
        assert_eq!((cmd, seq, status), (usbip::RET_UNLINK, 2, ECONNRESET));
        // The aborted read sends nothing; an unknown URB unlinks as already done.
        rig.unlink(3, 99);
        let (cmd, seq, status, _) = rig.ret();
        assert_eq!((cmd, seq, status), (usbip::RET_UNLINK, 3, 0));
        // The next request gets the next event.
        rig.submit(4, 1, 1, 16, [0; 8], &[]);
        rig.radio.queue_read(0x81, &event(0x0E, &[0x01, 0x03, 0x0C, 0x00]));
        let (cmd, seq, _, data) = rig.ret();
        assert_eq!((cmd, seq, data), (usbip::RET_SUBMIT, 4, event(0x0E, &[0x01, 0x03, 0x0C, 0x00])));
        rig.end();
    }

    #[test]
    fn emulated_descriptors_and_requests() {
        let mut rig = Rig::new();
        // Device descriptor and our serial string come from the link.
        rig.submit(1, 1, 0, 18, setup(0x80, 6, 0x0100, 0, 18), &[]);
        assert_eq!(rig.ret().3, rig.radio.device_descriptor());
        rig.submit(2, 1, 0, 255, setup(0x80, 6, 0x03E0, 0x0409, 255), &[]);
        assert_eq!(rig.ret().3, usbip::string_descriptor("WPODS0123456789ABCDEF"));
        // The configuration from the device, without remote wakeup.
        rig.radio.answers.lock().unwrap().insert((0x80, 6), Ok(vec![9, 2, 9, 0, 1, 1, 0, 0xA0, 50]));
        rig.submit(3, 1, 0, 9, setup(0x80, 6, 0x0200, 0, 9), &[]);
        assert_eq!(rig.ret().3, [9, 2, 9, 0, 1, 1, 0, 0x80, 50]);
        // No strings at all: our language list.
        rig.radio.answers.lock().unwrap().insert((0x80, 6), Err(31));
        rig.submit(4, 1, 0, 255, setup(0x80, 6, 0x0300, 0, 255), &[]);
        assert_eq!(rig.ret().3, usbip::ENGLISH_LANGUAGES);
        // Another failure is the errno of the Win32 error.
        rig.submit(5, 1, 0, 255, setup(0x80, 6, 0x0301, 0x0409, 255), &[]);
        assert_eq!(rig.ret().2, EPIPE);
        // MediaTek register access to a missing endpoint: writes dropped, reads as 0x63 requests.
        rig.submit(6, 0, 0, 4, setup(0x42, 0x02, 0x1234, 0x0070, 4), &[1, 2, 3, 4]);
        assert_eq!(rig.ret_out().2, 0);
        rig.radio.answers.lock().unwrap().insert((0xC0, 0x63), Ok(vec![5, 6, 7, 8]));
        rig.submit(7, 1, 0, 4, setup(0xC2, 0x01, 0x1234, 0x0070, 4), &[]);
        assert_eq!(rig.ret().3, [5, 6, 7, 8]);
        let last = rig.radio.controls.lock().unwrap().last().unwrap().0.to_le_bytes();
        assert_eq!(last, [0xC0, 0x63, 0x34, 0x12, 0x70, 0x00, 4, 0]);
        // Of the requests, only those without emulation reached the device.
        assert_eq!(rig.radio.controls.lock().unwrap().len(), 4);
        rig.end();
    }

    #[test]
    fn a_late_set_configuration_resets_the_adapter() {
        let mut rig = Rig::new();
        let resets = Arc::new(AtomicUsize::new(0));
        let r = resets.clone();
        rig.link.set_reset_requested(move || {
            r.fetch_add(1, Ordering::SeqCst);
        });
        rig.submit(1, 0, 0, 0, setup(0x00, 9, 1, 0, 0), &[]);
        rig.ret();
        rig.clock.0.fetch_add(100, Ordering::SeqCst);
        rig.submit(2, 0, 0, 0, setup(0x00, 9, 1, 0, 0), &[]);
        rig.ret();
        assert_eq!(resets.load(Ordering::SeqCst), 0, "a repeat during setup");
        rig.clock.0.fetch_add(SETUP_MS, Ordering::SeqCst);
        rig.submit(3, 0, 0, 0, setup(0x00, 9, 1, 0, 0), &[]);
        rig.ret();
        assert_eq!(resets.load(Ordering::SeqCst), 1);
        // 0 (driver unloading) starts over.
        rig.submit(4, 0, 0, 0, setup(0x00, 9, 0, 0, 0), &[]);
        rig.ret();
        rig.clock.0.fetch_add(SETUP_MS + 1, Ordering::SeqCst);
        rig.submit(5, 0, 0, 0, setup(0x00, 9, 1, 0, 0), &[]);
        rig.ret();
        assert_eq!(resets.load(Ordering::SeqCst), 1);
        assert!(rig.radio.controls.lock().unwrap().is_empty(), "WinUSB configured the device itself");
        rig.end();
    }

    #[test]
    fn own_packets_and_commands_join_windows_traffic() {
        let mut rig = Rig::new();
        // The proxy's own ACL PDU goes out on the ACL OUT pipe, fragments back to back.
        rig.link.send_acl(0x0040, vec![vec![0x40, 0x20, 1, 0, 9], vec![0x40, 0x10, 1, 0, 8]]);
        wait_for("our ACL", || rig.radio.writes().len() == 2);
        assert_eq!(rig.radio.writes()[1], (0x02, vec![0x40, 0x10, 1, 0, 8]));
        // The proxy's own HCI command goes through the control pipe as a class request.
        rig.link.send_command(vec![0x01, 0x10, 0x00]);
        wait_for("our command", || !rig.radio.controls.lock().unwrap().is_empty());
        let (s, data) = rig.radio.controls.lock().unwrap()[0].clone();
        assert_eq!(s.to_le_bytes(), [0x20, 0, 0, 0, 0, 0, 3, 0]);
        assert_eq!(data, [0x01, 0x10, 0x00]);
        assert!(rig.hci.own_command_pending());
        // A write error that means the radio is gone ends the link.
        *rig.radio.write_error.lock().unwrap() = 433;
        let packet = acl(0x0040, 0b10, &[0, 0, 0x40, 0]);
        rig.submit(1, 0, 2, packet.len() as u32, [0; 8], &packet);
        wait_for("the end", || rig.running.as_ref().is_some_and(|r| r.is_finished()));
        assert!(rig.link.device_lost());
        rig.end();
    }

    #[test]
    fn set_interface_and_call_audio() {
        let mut rig = Rig::new();
        rig.submit(1, 0, 0, 0, setup(0x01, 0x0B, 1, 1, 0), &[]);
        assert_eq!(rig.ret().2, 0);
        assert_eq!(*rig.radio.alternates.lock().unwrap(), [(1, 1)]);
        // Windows' iso URBs open the pipes; IN completions with SCO data get silence back until Windows sends.
        let mut iso = vec![0u8; 48];
        usbip::put_u32(&mut iso, 0, CMD_SUBMIT);
        usbip::put_u32(&mut iso, 4, 2);
        usbip::put_u32(&mut iso, 12, 1);
        usbip::put_u32(&mut iso, 16, 3);
        usbip::put_u32(&mut iso, 24, 9);
        usbip::put_u32(&mut iso, 32, 1);
        let mut d = [0u8; 16];
        usbip::put_u32(&mut d, 4, 9);
        iso.extend_from_slice(&d);
        rig.host.write_all(&iso).unwrap();
        wait_for("the IN pipe", || rig.radio.iso(0x83).is_some());
        let (pipe, done) = rig.radio.iso(0x83).unwrap();
        let urb = pipe.submitted.lock().unwrap()[0].clone();
        let data = vec![0x0B, 0x20, 6, 1, 2, 3, 4, 5, 6];
        done(urb, 0, Some(IsoResult { offsets: vec![0], actual: vec![9], status: vec![0], data: data.clone() }));
        let (cmd, seq, status, ret) = rig.ret();
        assert_eq!((cmd, seq, status), (usbip::RET_SUBMIT, 2, 0));
        assert_eq!(ret[..9], data);
        let (out, _) = rig.radio.iso(0x03).expect("silence pipe");
        let silence = out.submitted.lock().unwrap()[0].clone();
        assert!(silence.internal && !silence.is_in);
        assert_eq!(silence.data, [0x0B, 0x00, 6, 0, 0, 0, 0, 0, 0]);
        // Call audio ends: the outgoing pipe closes, and Windows' OUT data completes without going anywhere.
        rig.link.call_audio_ended();
        wait_for("the OUT pipe to close", || out.closed.load(Ordering::SeqCst));
        let mut iso = vec![0u8; 48];
        usbip::put_u32(&mut iso, 0, CMD_SUBMIT);
        usbip::put_u32(&mut iso, 4, 3);
        usbip::put_u32(&mut iso, 16, 3);
        usbip::put_u32(&mut iso, 24, 9);
        usbip::put_u32(&mut iso, 32, 1);
        iso.extend_from_slice(&[0; 9]);
        iso.extend_from_slice(&d);
        rig.host.write_all(&iso).unwrap();
        let (_, seq, status, ret) = rig.ret_out();
        assert_eq!((seq, status, u32_at(&ret, 8)), (3, 0, 9));
        assert_eq!(rig.radio.isos.lock().unwrap().len(), 2, "no pipe opened for it");
        // SET_INTERFACE alt 0 closes the interface's pipes.
        rig.submit(4, 0, 0, 0, setup(0x01, 0x0B, 0, 1, 0), &[]);
        rig.ret();
        assert!(pipe.closed.load(Ordering::SeqCst));
        rig.end();
    }

    #[test]
    fn voice_link_streams_on_the_call_audio_interface() {
        let mut rig = Rig::new();
        let info = VoiceLinkInfo { handle: 0x0105, tx_length: 60, transparent: true };
        rig.link.voice_link_changed(Some(info));
        wait_for("the voice pipes", || rig.radio.iso(0x83).is_some_and(|(p, _)| p.submitted.lock().unwrap().len() == TRANSPARENT_URBS));
        // Alt 6 does not exist: alt 1.
        assert_eq!(*rig.radio.alternates.lock().unwrap(), [(1, 6), (1, 1)]);
        let (input, done) = rig.radio.iso(0x83).unwrap();
        let (output, _) = rig.radio.iso(0x03).unwrap();
        // One packet in: its payload to the proxy, one packet out (silence from the proxy), the URB resubmitted.
        let urb = input.submitted.lock().unwrap()[0].clone();
        let mut data = vec![0x05, 0x01, 60];
        data.extend_from_slice(&[1; 60]);
        done(urb, 0, Some(IsoResult { offsets: vec![0, 63], actual: vec![63, 0], status: vec![0, 0], data }));
        let sent = output.submitted.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].data[..3], [0x05, 0x01, 60]);
        assert_eq!(sent[0].packets, 1);
        assert_eq!(input.submitted.lock().unwrap().len(), TRANSPARENT_URBS + 1);
        // Failures resubmit until MAX_VOICE_FAILURES in a row.
        for _ in 0..MAX_VOICE_FAILURES + 2 {
            let urb = input.submitted.lock().unwrap().last().unwrap().clone();
            done(urb, usbip::EPROTO, None);
        }
        assert_eq!(input.submitted.lock().unwrap().len(), TRANSPARENT_URBS + 1 + MAX_VOICE_FAILURES - 1);
        // The link goes away: pipes closed, alt 0.
        rig.link.voice_link_changed(None);
        wait_for("the voice link to stop", || rig.radio.alternates.lock().unwrap().last() == Some(&(1, 0)));
        assert!(input.closed.load(Ordering::SeqCst) && output.closed.load(Ordering::SeqCst));
        rig.end();
    }

    #[test]
    fn the_link_ends_with_the_connection() {
        let mut rig = Rig::new();
        rig.submit(1, 1, 1, 16, [0; 8], &[]);
        wait_for("the event read", || rig.link.live.lock().unwrap().contains_key(&1));
        // The host closes: the blocked read is aborted, the alternate settings go back to 0.
        rig.host.shutdown(std::net::Shutdown::Both).unwrap();
        wait_for("the end", || rig.running.as_ref().is_some_and(|r| r.is_finished()));
        assert_eq!(*rig.radio.alternates.lock().unwrap(), [(1, 0)]);
        assert!(!rig.link.device_lost());
        rig.end();
    }
}
