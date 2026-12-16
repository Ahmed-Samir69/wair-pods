//! HCI proxy between Windows' Bluetooth stack and the controller (`HciProxy.cs`). Hides the
//! service's own AAP channels (PSM 0x1001, local CIDs from 0x7F40, signaling ids from 0xC0), its
//! Hands-Free decline or HD voice session (RFCOMM, same ranges), its voice link and their
//! completed-packet counts from Windows; outbound ACL from both sides shares the controller
//! buffers, and ours never goes between fragments of a Windows L2CAP PDU.
//!
//! The I/O ends are traits the engine implements: [`AclSender`] and [`CommandSender`] (the radio
//! link's ACL OUT and control pipes), [`ProxyListener`] (its events), [`BluetoothRegistry`]
//! (Windows' cached device records). The app's side of an AAP channel is [`AapChannel`]'s message
//! queue, read by the AAP pipe's writer thread.
//!
//! Every entry point takes one lock (`gate`); listeners are called under it and must return at
//! once without calling back into the proxy. Delayed steps (C#'s `Task.Delay` continuations) are
//! timers fired by [`HciProxy::run_timers`]: [`HciProxy::new`] starts a thread for them, a proxy
//! made with [`HciProxy::with_clock`] (tests) is driven by hand.

// The engine (ported later) calls this API.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use wair_ipc::{aap as msg, error};

use super::avdtp::{AvdtpState, is_own_avdtp_answer};
use super::voice::{VoiceLink, VoiceLinkInfo};
use crate::hfp_ag::HandsFreeAg;
use crate::rfcomm;

pub(crate) const AAP_PSM: u16 = 0x1001;
pub(crate) const FIRST_CID: u16 = 0x7F40;
const OUR_MTU: u16 = msg::MAX_PACKET as u16;
/// Controller ACL buffers our own packets may hold at once.
const MAX_OURS_OUTSTANDING: usize = 1;
/// Windows' ACL OUT waiting this long for controller buffers is logged as a stall.
const STALLED_BUFFERS_MS: u64 = 500;
const OPEN_TIMEOUT_MS: u64 = 10_000;
pub(crate) const RFCOMM_PSM: u16 = 0x0003;
/// The whole Hands-Free decline normally takes well under a second; past this it is cut short.
const DECLINE_TIMEOUT_MS: u64 = 5000;
/// Hands-Free DLC up and no AT command yet: closing it ends the AirPods' wait.
const SILENT_TIMEOUT_MS: u64 = 1000;
const AT_ERROR: &[u8] = b"\r\nERROR\r\n";
const MIC_SETTLE_MS: u64 = 500;
/// A STOP right after a START is ignored: sent again this often while the AirPods still report the mic on.
const MIC_STOP_RETRY_MS: u64 = 300;
/// Under the engine's 3 s limit for an unanswered command.
const MAX_CALL_AUDIO_HOLD_MS: u64 = 2000;
/// AACP_STOP_AUDIO, as the app sends it.
pub(crate) const STOP_MICROPHONE: [u8; 12] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];
/// Poll latency asked for AirPods links. Windows asks 25 ms: the AirPods may send only when polled,
/// so their mic packets (one per 30 ms) waited a varying part of that and often went two at once.
const AIRPODS_POLL_LATENCY_US: u32 = 3750;

/// The least share of time Windows' LE scans listen: 1/8. Windows asked 11 ms in 640 (1.7%), which
/// missed the AirPods case's adverts, so the popup never showed.
const LE_SCAN_SHARE: u16 = 8;

/// MediaTek's opcode for Microsoft's HCI extension.
const MSFT_OPCODE: u16 = 0xFD30;
/// Microsoft extension features that watch LE adverts in the controller: RSSI and pattern monitors
/// (bits 2 and 3) and continuous monitoring (bit 5).
const MSFT_ADVERT_MONITORS: u64 = 0x2C;

/// Milliseconds on a monotonic clock (C#'s `Environment.TickCount64`); never 0.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

/// The process's monotonic clock, starting at one hour so 0 keeps meaning "never".
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 3_600_000
    }
}

/// The radio link's ACL OUT side for our own packets (C#'s `SetSender(Action<Urb>)`).
pub trait AclSender: Send + Sync {
    /// One of our L2CAP PDUs on `handle`, already fragmented into HCI ACL packets, written back to
    /// back in order (an internal URB with `Seq = handle`). Called under the proxy lock: queue it.
    fn send_acl(&self, handle: u16, fragments: Vec<Vec<u8>>);
}

/// The radio link's control pipe for our own HCI commands (C#'s `SetCommandSender`).
pub trait CommandSender: Send + Sync {
    /// Opcode, parameter length and parameters. Called under the proxy lock: queue it.
    fn send_command(&self, command: Vec<u8>);
}

/// The proxy's events (C#'s `ControllerTrouble`, `CallAudioStarted`, `CallAudioEnded`, `VoiceLinkChanged`).
pub trait ProxyListener: Send + Sync {
    /// The controller lost its state: Hardware_Error, or a changed local version (firmware reloaded
    /// or lost). Called on a thread of its own.
    fn controller_trouble(&self, _reason: &str) {}
    /// A SCO/eSCO link came up. Under the proxy lock.
    fn call_audio_started(&self) {}
    /// The last SCO/eSCO link closed. Under the proxy lock; return at once.
    fn call_audio_ended(&self) {}
    /// Our voice link came up (its info) or went down (`None`). Under the proxy lock; return at once.
    fn voice_link_changed(&self, _info: Option<VoiceLinkInfo>) {}
}

/// An AirPods proximity advert: address, kind (1 random), RSSI, Apple's data after the company ID.
pub type OnAdvert = dyn Fn(u64, u8, i16, &[u8]) + Send + Sync;

/// Windows' Bluetooth state as `BluetoothRegistry.cs` reads it.
pub trait BluetoothRegistry: Send + Sync {
    /// Whether Windows' Hands-Free service is on for `device` on the radio `radio`; `None` unknown.
    fn hands_free_enabled(&self, radio: u64, device: u64) -> Option<bool>;
    /// Whether Windows' cached SDP records list AAP (AirPods), and their Hands-Free RFCOMM channel (0 none).
    fn read_services(&self, device: u64) -> (bool, u8);
}

struct NoRegistry;

impl BluetoothRegistry for NoRegistry {
    fn hands_free_enabled(&self, _radio: u64, _device: u64) -> Option<bool> {
        None
    }
    fn read_services(&self, _device: u64) -> (bool, u8) {
        (false, 0)
    }
}

/// Read without the lock: Windows' unanswered command, our command waiting for its status.
pub(crate) struct Shared {
    /// Send time of Windows' unanswered command (0 = none pending).
    pub(crate) command_sent_at: AtomicU64,
    /// Opcode of our HCI command waiting for its status (0 = none).
    pub(crate) own_opcode: AtomicU16,
}

pub struct HciProxy {
    gate: Mutex<State>,
    /// Monitor.Wait/PulseAll on the gate in C#: controller buffers freed.
    buffers: Condvar,
    pub(crate) shared: Arc<Shared>,
    clock: Arc<dyn Clock>,
}

pub(crate) struct State {
    pub(crate) links: HashMap<u16, Link>,
    pub(crate) core: Core,
}

/// Everything under the gate except the links, so a link and the rest can be borrowed at once.
pub(crate) struct Core {
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) shared: Arc<Shared>,
    pub(crate) send: Option<Arc<dyn AclSender>>,
    pub(crate) send_command: Option<Arc<dyn CommandSender>>,
    pub(crate) listeners: Vec<Arc<dyn ProxyListener>>,
    pub(crate) registry: Arc<dyn BluetoothRegistry>,
    /// HD voice is on for the pair (set by the engine).
    pub(crate) hd_voice_on: Arc<dyn Fn(u64) -> bool + Send + Sync>,
    /// Every AirPods proximity advert the radio reports (set by the engine). Under the proxy lock.
    pub(crate) on_advert: Option<Arc<OnAdvert>>,
    pub(crate) acl_buffers: usize,
    pub(crate) acl_max_length: usize,
    pub(crate) le_shared: bool,
    pub(crate) outstanding: i64,
    next_cid: u16,
    event: [u8; 257],
    event_have: usize,
    pub(crate) events_out: ByteQueue,
    acl_head: [u8; 20],
    acl_head_have: usize,
    acl_route: Route,
    acl_remaining: usize,
    acl_handle: u16,
    acl_ours: Vec<u8>,
    acl_ours_have: usize,
    pub(crate) acl_out: ByteQueue,
    /// Bulk IN is parsed as ACL only after an HCI_Reset completed.
    acl_framed: bool,
    /// The controller's last reported version (Read_Local_Version answer).
    local_version: Option<[u8; 8]>,
    /// The controller's BD_ADDR (Read_BD_ADDR answer); 0 until Windows asked for it.
    pub(crate) local_address: u64,
    /// Open SCO/eSCO (call audio) links: handle -> device address.
    pub(crate) sco_links: HashMap<u16, u64>,
    /// The link whose call audio setup from Windows is held (one HCI command at a time), and since when.
    held_call_audio: Option<HeldCallAudio>,
    held_since: u64,
    /// The ACL link our voice link runs on (one at a time).
    pub(crate) voice_link: Option<u16>,
    timers: Vec<(u64, Timer)>,
    serial: u64,
    repeats: Repeats,
}

#[derive(Clone, Copy)]
struct HeldCallAudio {
    handle: u16,
    link_id: u64,
    address: u64,
}

/// A delayed step: what it acts on is named by handle and serial, so a step for an object that was
/// replaced in the meantime does nothing.
#[derive(Clone, Debug)]
pub(crate) enum Timer {
    CutDeclineShort { handle: u16, link_id: u64, decline_id: u64, delay_ms: u64 },
    OwnAvdtpTimeout { handle: u16, link_id: u64, avdtp_id: u64, signal: u8, sent: u32 },
    OwnAvdtpRetry { handle: u16, link_id: u64, avdtp_id: u64, signal: u8, sent: u32 },
    RecheckGateway { address: u64 },
    VoiceTimeout { handle: u16, link_id: u64, voice_id: u64, generation: u32, why: &'static str },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Route {
    Undecided,
    Windows,
    Ours,
}

/// One ACL link (BR/EDR, or LE when `le`) as the controller reported it.
pub(crate) struct Link {
    /// Tells this link from a later one on the same handle.
    pub(crate) id: u64,
    /// Still in the proxy's links (false once disconnected or reset).
    pub(crate) alive: bool,
    pub(crate) handle: u16,
    pub(crate) address: u64,
    pub(crate) le: bool,
    pub(crate) encrypted: bool,
    /// Call audio (SCO/eSCO) is being set up or is up on this link.
    pub(crate) call_audio: bool,
    /// The app's last mic write was START (the AirPods' mic streams over AAP).
    pub(crate) mic_streaming: bool,
    /// The AirPods report their mic streaming over AAP (audio state 0x0E, bit 0x20).
    pub(crate) mic_reported: bool,
    /// Time of the last mic START or STOP, or of the AirPods reporting it off; 0 = none.
    pub(crate) mic_changed_at: u64,
    pub(crate) mic_stop_sent_at: u64,
    /// Per packet sent and not yet completed, in order: true = ours.
    pub(crate) owners: VecDeque<bool>,
    pub(crate) windows_remaining: i64,
    pub(crate) inbound_ours: bool,
    rx_pdu: Option<Vec<u8>>,
    rx_have: usize,
    pub(crate) aap: Option<Arc<AapChannel>>,
    /// Windows' cached SDP records of the device list AAP (PSM 0x1001): AirPods.
    pub(crate) aap_device: bool,
    pub(crate) decline: Option<HandsFreeDecline>,
    /// HD voice: our voice link on this link, and an app channel waiting for Hands-Free to connect.
    pub(crate) voice: Option<VoiceLink>,
    pub(crate) voice_wanted: Option<Arc<AapChannel>>,
    /// HD voice: our Hands-Free retries on this link since HD voice was switched, and the end of the current pause.
    pub(crate) gateway_retries: usize,
    pub(crate) gateway_not_before: u64,
    /// Windows' own RFCOMM channels (its CIDs); its requests (id -> its CID) and those the AirPods
    /// answered (their CID -> its CID); the AirPods' requests to it (their CIDs).
    pub(crate) windows_rfcomm: HashSet<u16>,
    pub(crate) rfcomm_requests: HashMap<u8, u16>,
    pub(crate) rfcomm_answered: HashMap<u16, u16>,
    pub(crate) rfcomm_incoming: HashSet<u16>,
    /// Windows' A2DP stream on this link (AVDTP channels, state), once its channels were seen.
    pub(crate) avdtp: Option<AvdtpState>,
    /// Windows' L2CAP requests for AVDTP (id -> its CID) and the AirPods' AVDTP channel requests (their CIDs).
    pub(crate) avdtp_requests: HashMap<u8, u16>,
    pub(crate) avdtp_incoming: HashSet<u16>,
    /// The A2DP stream is held for our voice link; the rest of a dropped media PDU is dropped too.
    pub(crate) a2dp_held: bool,
    /// The hold only restarts the stream after the AirPods' mic stopped: released once SUSPEND is done.
    pub(crate) a2dp_restart: bool,
    pub(crate) dropping_pdu: bool,
    pub(crate) next_id: u8,
    pub(crate) ids: HashMap<u8, Request>,
}

impl Link {
    fn new(id: u64, handle: u16, address: u64, le: bool) -> Self {
        Self {
            id,
            alive: true,
            handle,
            address,
            le,
            encrypted: false,
            call_audio: false,
            mic_streaming: false,
            mic_reported: false,
            mic_changed_at: 0,
            mic_stop_sent_at: 0,
            owners: VecDeque::new(),
            windows_remaining: 0,
            inbound_ours: false,
            rx_pdu: None,
            rx_have: 0,
            aap: None,
            aap_device: false,
            decline: None,
            voice: None,
            voice_wanted: None,
            gateway_retries: 0,
            gateway_not_before: 0,
            windows_rfcomm: HashSet::new(),
            rfcomm_requests: HashMap::new(),
            rfcomm_answered: HashMap::new(),
            rfcomm_incoming: HashSet::new(),
            avdtp: None,
            avdtp_requests: HashMap::new(),
            avdtp_incoming: HashSet::new(),
            a2dp_held: false,
            a2dp_restart: false,
            dropping_pdu: false,
            next_id: 0xC0,
            ids: HashMap::new(),
        }
    }

    pub(crate) fn has_aap(&self, ch: &Arc<AapChannel>) -> bool {
        self.aap.as_ref().is_some_and(|a| Arc::ptr_eq(a, ch))
    }
}

/// Our pending signaling request; `channel` is `None` once the app gave up and for the Hands-Free
/// decline, `cid` is our CID in the response.
#[derive(Clone)]
pub(crate) struct Request {
    pub(crate) channel: Option<Arc<AapChannel>>,
    pub(crate) code: u8,
    pub(crate) cid: u16,
}

/// Our RFCOMM channel to the AirPods' Hands-Free service (see `prepare_decline`); hidden from Windows.
pub(crate) struct HandsFreeDecline {
    pub(crate) id: u64,
    pub(crate) local_cid: u16,
    /// The AirPods' Hands-Free server channel as seen from the session initiator (direction bit 0).
    pub(crate) dlci: u8,
    pub(crate) remote_cid: u16,
    pub(crate) remote_configured: bool,
    pub(crate) local_configured: bool,
    pub(crate) step: DeclineStep,
    /// HD voice: the session stays up as our Hands-Free gateway instead of being declined.
    pub(crate) gateway: Option<HandsFreeAg>,
    /// Frames the AirPods allow us to send (RFCOMM credits), and their frames not yet given credits back.
    pub(crate) remote_credits: i32,
    pub(crate) received: i32,
}

impl HandsFreeDecline {
    pub(crate) fn new(id: u64, local_cid: u16, channel: u8, gateway: Option<HandsFreeAg>) -> Self {
        Self {
            id,
            local_cid,
            dlci: channel << 1,
            remote_cid: 0,
            remote_configured: false,
            local_configured: false,
            step: DeclineStep::Waiting,
            gateway,
            remote_credits: 0,
            received: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum DeclineStep {
    /// For encryption.
    Waiting,
    /// L2CAP connection and configuration.
    Connecting,
    /// SABM on DLC 0 sent.
    Mux,
    /// Parameter Negotiation (credit-based flow control) for the Hands-Free DLC sent.
    Pn,
    /// SABM on the Hands-Free DLC sent.
    Dlc,
    /// Hands-Free DLC up, waiting for the AirPods' first AT command.
    Open,
    /// DISC on the Hands-Free DLC sent.
    ClosingDlc,
    /// DISC on DLC 0 sent.
    ClosingMux,
    /// L2CAP Disconnection Request sent.
    Closing,
}

impl HciProxy {
    /// A proxy on the system clock, with a thread firing its timers while it lives.
    pub fn new() -> Arc<Self> {
        let proxy = Arc::new(Self::build(Arc::new(SystemClock)));
        let weak: Weak<Self> = Arc::downgrade(&proxy);
        std::thread::Builder::new()
            .name("hci timers".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(10));
                    let Some(proxy) = weak.upgrade() else { break };
                    proxy.run_timers();
                }
            })
            .expect("hci timer thread");
        proxy
    }

    /// A proxy on `clock` whose timers fire only when [`Self::run_timers`] is called.
    #[cfg(test)]
    pub fn with_clock(clock: Arc<dyn Clock>) -> Arc<Self> {
        Arc::new(Self::build(clock))
    }

    fn build(clock: Arc<dyn Clock>) -> Self {
        let shared = Arc::new(Shared { command_sent_at: AtomicU64::new(0), own_opcode: AtomicU16::new(0) });
        let now = clock.now_ms();
        let core = Core {
            clock: clock.clone(),
            shared: shared.clone(),
            send: None,
            send_command: None,
            listeners: Vec::new(),
            registry: Arc::new(NoRegistry),
            hd_voice_on: Arc::new(|_| false),
            on_advert: None,
            acl_buffers: 0,
            acl_max_length: 1021,
            le_shared: false,
            outstanding: 0,
            next_cid: FIRST_CID,
            event: [0; 257],
            event_have: 0,
            events_out: ByteQueue::default(),
            acl_head: [0; 20],
            acl_head_have: 0,
            acl_route: Route::Undecided,
            acl_remaining: 0,
            acl_handle: 0,
            acl_ours: Vec::new(),
            acl_ours_have: 0,
            acl_out: ByteQueue::default(),
            acl_framed: false,
            local_version: None,
            local_address: 0,
            sco_links: HashMap::new(),
            held_call_audio: None,
            held_since: 0,
            voice_link: None,
            timers: Vec::new(),
            serial: 0,
            repeats: Repeats { counts: HashMap::new(), since: now },
        };
        Self { gate: Mutex::new(State { links: HashMap::new(), core }), buffers: Condvar::new(), shared, clock }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.gate.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Fires the timers that are due.
    pub fn run_timers(&self) {
        let mut st = self.lock();
        loop {
            let now = self.clock.now_ms();
            let due = st.core.timers.iter().enumerate().filter(|(_, t)| t.0 <= now).min_by_key(|(_, t)| t.0).map(|(i, _)| i);
            let Some(i) = due else { break };
            let (_, timer) = st.core.timers.remove(i);
            st.fire(timer);
        }
        drop(st);
        self.buffers.notify_all();
    }

    pub fn add_listener(&self, listener: Arc<dyn ProxyListener>) {
        self.lock().core.listeners.push(listener);
    }

    pub fn remove_listener(&self, listener: &Arc<dyn ProxyListener>) {
        self.lock().core.listeners.retain(|l| !Arc::ptr_eq(l, listener));
    }

    /// What `BluetoothRegistry.cs` would read (Hands-Free on in Windows, cached services).
    pub fn set_registry(&self, registry: Arc<dyn BluetoothRegistry>) {
        self.lock().core.registry = registry;
    }

    /// Whether HD voice is on for a pair (C#'s `HdVoiceOn` property, set by the engine).
    pub fn set_hd_voice_on(&self, hd_voice_on: Arc<dyn Fn(u64) -> bool + Send + Sync>) {
        self.lock().core.hd_voice_on = hd_voice_on;
    }

    /// Hands every AirPods proximity advert to `on_advert`, under the proxy lock: it must return at once.
    pub fn set_on_advert(&self, on_advert: Arc<OnAdvert>) {
        self.lock().core.on_advert = Some(on_advert);
    }

    pub fn call_audio_active(&self) -> bool {
        !self.lock().core.sco_links.is_empty()
    }

    /// The controller's Bluetooth company ID from its last Read_Local_Version answer; `None` before one.
    pub fn manufacturer(&self) -> Option<u16> {
        self.lock().core.local_version.map(|v| u16::from_le_bytes([v[4], v[5]]))
    }

    /// How long Windows' last HCI command has waited for its answer (0 when answered).
    pub fn unanswered_ms(&self) -> u64 {
        let sent = self.shared.command_sent_at.load(Ordering::SeqCst);
        if sent == 0 { 0 } else { self.clock.now_ms().saturating_sub(sent) }
    }

    /// Sets the radio link that sends the proxy's packets; `None` when the radio is detached.
    pub fn set_sender(&self, send: Option<Arc<dyn AclSender>>) {
        {
            let mut st = self.lock();
            let why = if send.is_none() { "radio detached" } else { "radio attached" };
            st.core.send = send;
            // The next session may run another adapter.
            st.core.local_version = None;
            st.reset(why, true);
        }
        self.buffers.notify_all();
        // A command sent to the previous radio will never be answered.
        self.shared.command_sent_at.store(0, Ordering::SeqCst);
    }

    /// Windows' QoS_Setup for AirPods goes to the radio with a shorter latency, and its LE scans
    /// with a longer window.
    pub fn rewrite_command(&self, command: &mut [u8]) {
        widen_le_scan(command);
        if command.len() < 3 + 20 || u16_at(command, 0) != 0x0807 {
            return;
        }
        let st = self.lock();
        let handle = u16_at(command, 3) & 0x0FFF;
        let Some(link) = st.links.get(&handle).filter(|l| l.aap_device) else { return };
        let asked = u32::from_le_bytes([command[15], command[16], command[17], command[18]]);
        command[15..19].copy_from_slice(&AIRPODS_POLL_LATENCY_US.to_le_bytes());
        log::info!(target: "hci", "{:012X}: QoS_Setup latency {asked} -> {AIRPODS_POLL_LATENCY_US} us", link.address);
    }

    /// HCI command from Windows (control OUT, class request). True when it must not reach the radio
    /// while [`Self::call_audio_held`] is true.
    pub fn on_command(&self, command: &[u8]) -> bool {
        if command.len() < 3 {
            return false;
        }
        let mut held = false;
        let opcode = u16_at(command, 0);
        // Vendor commands (OGF 0x3F) may be answered outside the event pipe (Intel's bootloader
        // answers on the bulk pipe, MediaTek's WMT commands through a vendor request): not timed.
        if opcode >> 10 != 0x3F {
            self.shared.command_sent_at.store(self.clock.now_ms(), Ordering::SeqCst);
        }
        let mut st = self.lock();
        let now = self.clock.now_ms();
        // First 32 parameter bytes of each opcode's first command, vendor ones included; never key material.
        if st.core.repeats.first_of_kind(&format!("command 0x{opcode:04X}"), now) {
            if carries_key(opcode) {
                log::info!(target: "hci", "command 0x{opcode:04X} (parameters not logged: they carry a key)");
            } else {
                log::info!(target: "hci", "command 0x{opcode:04X} {}", hex(&command[3..command.len().min(35)]));
            }
        }
        let State { links, core } = &mut *st;
        if (opcode == 0x0428 || opcode == 0x043D) && command.len() >= 5 {
            // (Enhanced_)Setup_Synchronous_Connection on an ACL link: Windows starts call audio.
            if let Some(link) = links.get_mut(&(u16_at(command, 3) & 0x0FFF)) {
                set_call_audio(link, true, "Windows sets up call audio");
                held = core.hold_for_mic(link);
            }
        } else if (opcode == 0x0429 || opcode == 0x043E) && command.len() >= 9 {
            // (Enhanced_)Accept_Synchronous_Connection_Request: Windows accepts the device's call audio.
            if let Some(link) = find_link(links, read_address(&command[3..])) {
                set_call_audio(link, true, "Windows accepts call audio");
            }
        } else if opcode == 0x042A && command.len() >= 9 {
            // Reject_Synchronous_Connection_Request: no call audio after all.
            let address = read_address(&command[3..]);
            let sco = core.has_sco(address);
            if let Some(link) = find_link(links, address) {
                set_call_audio(link, sco, "Windows rejects call audio");
            }
        }
        if opcode == 0x0C03 {
            st.reset("HCI_Reset", false);
            st.core.acl_buffers = 0;
        } else if opcode == 0x0C31 && command.len() >= 4 && (command[3] & 1) != 0 {
            // Windows does not use this; if on, the controller would wait for acks of the packets consumed here.
            log::warn!(target: "hci", "Windows enabled controller-to-host ACL flow control: AAP traffic may stall");
        }
        drop(st);
        self.buffers.notify_all();
        held
    }

    // The interrupt and bulk IN pipes are byte streams: a packet may span transfers and a transfer
    // may hold several, so both are parsed across transfers and Windows gets only bytes already
    // routed to it, in pieces fitting its requests.

    /// Feeds one event-pipe transfer. `complete`: it ended with a short packet, so an event still
    /// incomplete lost bytes (cancelled read) and is dropped to keep later events aligned.
    pub fn feed_events(&self, data: &[u8], complete: bool) {
        {
            let mut st = self.lock();
            st.feed_events(data);
            if complete && st.core.event_have > 0 {
                log::warn!(target: "hci", "incomplete event dropped ({} bytes of 0x{:02X})", st.core.event_have, st.core.event[0]);
                st.core.event_have = 0;
            }
        }
        self.buffers.notify_all();
    }

    /// Feeds one ACL IN transfer from the controller: Windows' packets are queued for it, ours consumed.
    pub fn feed_acl(&self, data: &[u8]) {
        self.lock().feed_acl(data);
    }

    /// Moves queued event or ACL bytes for Windows into `dest`: (bytes, a packet ended there); 0 when none.
    pub fn take(&self, events: bool, dest: &mut [u8]) -> (usize, bool) {
        let mut st = self.lock();
        if events { st.core.events_out.take(dest) } else { st.core.acl_out.take(dest) }
    }

    /// Returns bytes from [`Self::take`] whose transfer Windows cancelled, for the next one.
    pub fn put_back(&self, events: bool, data: Vec<u8>, ended: bool) {
        let mut st = self.lock();
        if events { st.core.events_out.put_back(data, ended) } else { st.core.acl_out.put_back(data, ended) }
    }

    /// Waits for a free controller ACL buffer per counted packet of one Windows bulk OUT transfer,
    /// then records them as sent. False when cancelled while waiting.
    pub fn reserve_out(&self, packets: &[u8], cancelled: &dyn Fn() -> bool) -> bool {
        let mut st = self.lock();
        let mut wait_start: Option<u64> = None;
        let mut stall_logged = false;
        let mut stalled_at = 0;
        loop {
            if cancelled() {
                return false;
            }
            let needed = st.counted(packets);
            let core = &st.core;
            if core.acl_buffers == 0 || needed == 0 || core.outstanding + needed as i64 <= core.acl_buffers as i64 {
                break;
            }
            let now = self.clock.now_ms();
            match wait_start {
                None => wait_start = Some(now),
                Some(start) if !stall_logged && now.saturating_sub(start) > STALLED_BUFFERS_MS => {
                    stall_logged = true;
                    stalled_at = now;
                    log::warn!(target: "hci", "ACL OUT (Windows') waiting for controller buffers over {STALLED_BUFFERS_MS} ms: {} of {} outstanding ({})", core.outstanding, core.acl_buffers, st.owners_text());
                }
                Some(_) => {}
            }
            st = self.buffers.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(PoisonError::into_inner).0;
        }
        if stall_logged {
            log::info!(target: "hci", "controller buffers free again after {} ms", self.clock.now_ms().saturating_sub(stalled_at) + STALLED_BUFFERS_MS);
        }
        st.record(packets, false);
        true
    }

    /// Records all fragments of one of our PDUs as sent if buffers are free for all of them now,
    /// else returns false so Windows' traffic never waits behind ours. Ours hold at most
    /// MAX_OURS_OUTSTANDING buffers (or the fragment count), so AirPods that stop taking our packets
    /// (e.g. busy with another device) cannot starve Windows.
    pub fn try_reserve_own(&self, fragments: &[Vec<u8>]) -> bool {
        let mut st = self.lock();
        let needed: usize = fragments.iter().map(|f| st.counted(f)).sum();
        let core = &st.core;
        if core.acl_buffers != 0
            && needed != 0
            && (core.outstanding + needed as i64 > core.acl_buffers as i64 || st.ours_outstanding() + needed > MAX_OURS_OUTSTANDING.max(needed))
        {
            return false;
        }
        for f in fragments {
            st.record(f, true);
        }
        true
    }

    /// Undoes [`Self::reserve_out`] for a transfer the controller did not take.
    pub fn unreserve_out(&self, packets: &[u8]) {
        {
            let mut st = self.lock();
            let State { links, core } = &mut *st;
            for_each_packet(packets, |handle, _, _| {
                if let Some(link) = links.get_mut(&handle)
                    && core.counted(link)
                    && link.owners.pop_back().is_some()
                {
                    core.outstanding -= 1;
                }
            });
        }
        self.buffers.notify_all();
    }

    /// Whether our packets for `handle` must wait: Windows is in the middle of a PDU there.
    pub fn must_defer(&self, handle: u16) -> bool {
        self.lock().links.get(&handle).is_some_and(|l| l.windows_remaining > 0)
    }

    pub fn link_exists(&self, handle: u16) -> bool {
        self.lock().links.contains_key(&handle)
    }

    /// Opens the AAP channel on Windows' ACL link; the error is a [`wair_ipc::error`] code.
    pub fn open(&self, address: u64, client_gone: &dyn Fn() -> bool) -> Result<Arc<AapChannel>, u32> {
        let ch = self.begin_open(address)?;
        let error = self.wait_open(&ch, client_gone);
        if error != 0 {
            log::warn!(target: "aap", "{address:012X}: channel not opened, error {error}");
            self.close(&ch);
            return Err(error);
        }
        log::info!(target: "aap", "{address:012X}: channel open (local 0x{:04X}, remote 0x{:04X})", ch.local_cid, ch.remote_cid());
        Ok(ch)
    }

    /// The first half of [`Self::open`]: the channel, its Connection Request sent once the link is encrypted.
    pub fn begin_open(&self, address: u64) -> Result<Arc<AapChannel>, u32> {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        let mut found = None;
        for l in links.values_mut() {
            if l.address == address && !l.le {
                found = Some(l);
            }
        }
        let Some(link) = found else { return Err(error::NOT_CONNECTED) };
        if link.aap.is_some() {
            return Err(error::BUSY);
        }
        let ch = Arc::new(AapChannel::new(link.handle, link.id, core.next_cid()));
        link.aap = Some(ch.clone());
        if link.encrypted {
            core.connect(link, &ch);
        }
        log::info!(target: "aap", "{address:012X}: opening channel 0x{:04X}{}", ch.local_cid, if link.encrypted { "" } else { " after encryption" });
        Ok(ch)
    }

    /// The second half of [`Self::open`]: waits for the channel's result (0 open), at most 10 s.
    pub fn wait_open(&self, ch: &AapChannel, client_gone: &dyn Fn() -> bool) -> u32 {
        let start = self.clock.now_ms();
        let mut opened = ch.opened.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(result) = *opened {
                return result;
            }
            if client_gone() || self.clock.now_ms().saturating_sub(start) >= OPEN_TIMEOUT_MS {
                return error::TIMEOUT;
            }
            opened = ch.opened_changed.wait_timeout(opened, Duration::from_millis(50)).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Sends one AAP packet; false when the channel is no longer open.
    pub fn send(&self, ch: &Arc<AapChannel>, packet: &[u8]) -> bool {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        if !ch.is_open() {
            return false;
        }
        let Some(link) = channel_link(links, ch).filter(|l| l.has_aap(ch)) else { return false };
        if let Some(start) = mic_command(packet) {
            if start && link.call_audio {
                // Hands-Free has the mic: a stream started now makes the AirPods refuse call audio or drop the link.
                log::info!(target: "aap", "{:012X}: mic START dropped, call audio is starting or up", link.address);
                return true;
            }
            link.mic_streaming = start;
            link.mic_changed_at = core.now();
        }
        core.send_l2cap(link.handle, ch.remote_cid(), packet);
        true
    }

    /// True while Windows' held call audio setup must still wait: the AirPods report their mic on
    /// (STOP is sent again every MIC_STOP_RETRY_MS) or it changed under MIC_SETTLE_MS ago. At most
    /// MAX_CALL_AUDIO_HOLD_MS, then it goes anyway.
    pub fn call_audio_held(&self) -> bool {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        let Some(held) = core.held_call_audio else { return false };
        let now = core.now();
        let current = links.get_mut(&held.handle).filter(|l| l.id == held.link_id);
        let mut reported = false;
        if let Some(link) = current {
            reported = link.mic_reported;
            if now.saturating_sub(core.held_since) < MAX_CALL_AUDIO_HOLD_MS {
                if link.mic_reported {
                    if now.saturating_sub(link.mic_stop_sent_at) >= MIC_STOP_RETRY_MS {
                        core.stop_mic(link, now);
                    }
                    return true;
                }
                if now.saturating_sub(link.mic_changed_at) < MIC_SETTLE_MS {
                    return true;
                }
            }
        }
        core.held_call_audio = None;
        log::info!(
            target: "hci",
            "{:012X}: call audio setup released after {} ms{}",
            held.address,
            now.saturating_sub(core.held_since),
            if reported { ", the AirPods still report the mic on" } else { "" }
        );
        false
    }

    /// Closes the channel for the app, disconnecting it at the AirPods if the link is still up.
    pub fn close(&self, ch: &Arc<AapChannel>) {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        // A channel whose link is gone was ended with it (its voice link too).
        let Some(link) = channel_link(links, ch) else { return };
        let owns_voice = link.voice.as_ref().is_some_and(|v| Arc::ptr_eq(&v.owner, ch));
        if owns_voice || link.voice_wanted.as_ref().is_some_and(|w| Arc::ptr_eq(w, ch)) {
            core.stop_voice(link, "the app closed its channel");
        }
        if !link.has_aap(ch) {
            return;
        }
        if ch.remote_cid() != 0 {
            core.signal(link, None, 0x06, &cids(ch.remote_cid(), ch.local_cid), 0);
        }
        log::info!(target: "aap", "{:012X}: channel 0x{:04X} closed by the app", link.address, ch.local_cid);
        drop_channel(link, ch);
        ch.end(0);
    }
}

impl State {
    /// Queued bytes for Windows are kept on HCI_Reset: its own Command Complete may be among them
    /// (an Intel bootloader answers on the bulk pipe).
    pub(crate) fn reset(&mut self, why: &str, drop_queued: bool) {
        let core = &mut self.core;
        core.sco_links.clear();
        for link in self.links.values_mut() {
            end_channel(link, error::NOT_CONNECTED);
        }
        if !self.links.is_empty() {
            log::info!(target: "hci", "link state reset: {why}");
        }
        let mut old = std::mem::take(&mut self.links);
        for link in old.values_mut() {
            link.alive = false;
        }
        // Our voice link went with the controller's state; nothing is sent to the radio for it.
        if let Some(handle) = core.voice_link
            && let Some(link) = old.get_mut(&handle)
        {
            core.end_voice_on_link_loss(link);
        }
        core.shared.own_opcode.store(0, Ordering::SeqCst);
        core.outstanding = 0;
        core.acl_head_have = 0;
        core.acl_route = Route::Undecided;
        core.acl_ours = Vec::new();
        core.acl_ours_have = 0;
        core.acl_framed = false;
        if drop_queued {
            core.event_have = 0;
            core.events_out.clear();
            core.acl_out.clear();
        }
    }

    fn feed_events(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let core = &mut self.core;
            let need = if core.event_have < 2 { 2 } else { 2 + usize::from(core.event[1]) };
            let n = (need - core.event_have).min(data.len());
            core.event[core.event_have..core.event_have + n].copy_from_slice(&data[..n]);
            core.event_have += n;
            data = &data[n..];
            if core.event_have >= 2 && core.event_have == 2 + usize::from(core.event[1]) {
                let e = core.event[..core.event_have].to_vec();
                core.event_have = 0;
                if let Some(keep) = self.on_event(e) {
                    self.core.events_out.add(keep);
                }
            }
        }
    }

    fn feed_acl(&mut self, mut data: &[u8]) {
        if !self.core.acl_framed {
            // Before the first HCI_Reset the bulk pipe is not an ACL stream (Intel bootloaders send
            // their events there during firmware download): passed through as is, and it answers
            // the pending command.
            self.core.acl_out.add(data.to_vec());
            self.core.acl_out.end();
            self.core.shared.command_sent_at.store(0, Ordering::SeqCst);
            return;
        }
        while !data.is_empty() {
            let core = &mut self.core;
            if core.acl_route == Route::Undecided {
                let need = core.acl_header_needed();
                if core.acl_head_have < need {
                    let n = (need - core.acl_head_have).min(data.len());
                    core.acl_head[core.acl_head_have..core.acl_head_have + n].copy_from_slice(&data[..n]);
                    core.acl_head_have += n;
                    data = &data[n..];
                    // Route as soon as the header is complete: the controller's next transfer may never come.
                    if core.acl_head_have < core.acl_header_needed() {
                        continue;
                    }
                }
                self.decide_acl();
            } else {
                let n = core.acl_remaining.min(data.len());
                if core.acl_route == Route::Windows {
                    core.acl_out.add(data[..n].to_vec());
                } else {
                    core.acl_ours[core.acl_ours_have..core.acl_ours_have + n].copy_from_slice(&data[..n]);
                    core.acl_ours_have += n;
                }
                core.acl_remaining -= n;
                data = &data[n..];
            }
            if self.core.acl_route != Route::Undecided && self.core.acl_remaining == 0 {
                self.finish_acl();
            }
        }
    }

    fn decide_acl(&mut self) {
        let State { links, core } = self;
        let head = core.acl_head[..core.acl_head_have].to_vec();
        let handle = u16_at(&head, 0) & 0x0FFF;
        let pb = (head[1] >> 4) & 3;
        let total = 4 + usize::from(u16_at(&head, 2));
        let mut ours = false;
        if let Some(link) = links.get_mut(&handle) {
            if pb != 1 {
                link.inbound_ours = false;
                if head.len() >= 8 {
                    let cid = u16_at(&head, 6);
                    let sig = &head[8..];
                    link.inbound_ours = link.aap.as_ref().is_some_and(|c| cid == c.local_cid)
                        || link.decline.as_ref().is_some_and(|d| cid == d.local_cid)
                        || (cid == 0x0001 && core.signaling_is_ours(link, sig))
                        || (cid == 0x0001 && (link.aap.is_some() || link.decline.is_some() || !link.ids.is_empty()) && has_several_commands(&head))
                        || is_own_avdtp_answer(link, cid, sig);
                    if cid == 0x0001 && !link.inbound_ours {
                        core.note_inbound_signaling(link, sig);
                    }
                    if cid == 0x0001 && !link.inbound_ours && !link.ids.is_empty() && head.len() >= 10 {
                        log::info!(target: "aap", "{:012X}: signaling 0x{:02X} id 0x{:02X} for Windows while ours wait ({})", link.address, head[8], head[9], link.ids.len());
                    }
                }
            }
            ours = link.inbound_ours;
        }
        core.acl_handle = handle;
        core.acl_remaining = total - head.len();
        if ours {
            core.acl_route = Route::Ours;
            core.acl_ours = vec![0; total];
            core.acl_ours[..head.len()].copy_from_slice(&head);
            core.acl_ours_have = head.len();
        } else {
            core.acl_route = Route::Windows;
            core.acl_out.add(head);
        }
        core.acl_head_have = 0;
    }

    fn finish_acl(&mut self) {
        let State { links, core } = self;
        if core.acl_route == Route::Ours {
            if let Some(link) = links.get_mut(&core.acl_handle) {
                let ours = std::mem::take(&mut core.acl_ours);
                let payload = &ours[4..core.acl_ours_have];
                if ((ours[1] >> 4) & 3) != 1 {
                    core.start_pdu(link, payload);
                } else {
                    core.continue_pdu(link, payload);
                }
            }
        } else if core.acl_route == Route::Windows {
            core.acl_out.end();
        }
        core.acl_route = Route::Undecided;
        core.acl_ours = Vec::new();
        core.acl_ours_have = 0;
    }

    fn on_event(&mut self, e: Vec<u8>) -> Option<Vec<u8>> {
        self.core.log_event(&e);
        if let Some(on_advert) = &self.core.on_advert {
            for_each_proximity_advert(&e, |address, kind, rssi, data| on_advert(address, kind, rssi, data));
        }
        let e = self.on_voice_event(e)?;
        let e = hide_advert_monitors(e);
        if e[0] == 0x0E || e[0] == 0x0F {
            self.core.shared.command_sent_at.store(0, Ordering::SeqCst);
        }
        if e[0] == 0x13 && e.len() >= 3 && e.len() >= 3 + (4 * usize::from(e[2])) {
            return self.on_completed_packets(e);
        }
        let State { links, core } = self;
        match e[0] {
            0x0E if e.len() >= 6 && e[5] == 0 => core.on_command_complete(&e),
            0x10 => {
                log::warn!(target: "hci", "controller hardware error 0x{:02X}", e.get(2).copied().unwrap_or(0));
                core.raise_trouble("hardware error");
            }
            0x0F if e.len() >= 6 && e[2] != 0 && matches!(u16_at(&e, 4), 0x0428 | 0x043D | 0x0429 | 0x043E) => {
                // Windows' call audio setup or accept failed at once (the status names no link).
                for link in links.values_mut() {
                    if !core.has_sco(link.address) {
                        set_call_audio(link, false, &format!("call audio setup refused, status 0x{:02X}", e[2]));
                    }
                }
            }
            0x04 if e.len() >= 12 && (e[11] == 0x00 || e[11] == 0x02) => {
                // Connection_Request for an SCO/eSCO link: the device asks for call audio.
                if let Some(requester) = find_link(links, read_address(&e[2..])) {
                    set_call_audio(requester, true, "the device asks for call audio");
                }
            }
            0x2C if e.len() >= 11 => {
                // Synchronous_Connection_Complete: a call audio (SCO/eSCO) link is up, or its setup failed.
                let handle = u16_at(&e, 3) & 0x0FFF;
                let address = read_address(&e[5..]);
                if e[2] == 0 {
                    core.sco_links.insert(handle, address);
                    log::info!(target: "hci", "call audio link 0x{handle:03X} up");
                    for l in &core.listeners {
                        l.call_audio_started();
                    }
                    if let Some(acl) = find_link(links, address) {
                        set_call_audio(acl, true, "call audio link up");
                    }
                } else {
                    let sco = core.has_sco(address);
                    if let Some(acl) = find_link(links, address) {
                        set_call_audio(acl, sco, &format!("call audio setup failed, status 0x{:02X}", e[2]));
                    }
                }
            }
            0x03 if e.len() >= 13 && e[2] == 0 && e[11] == 1 => {
                let handle = u16_at(&e, 3) & 0x0FFF;
                let address = read_address(&e[5..]);
                let id = core.serial();
                let mut link = Link::new(id, handle, address, false);
                log::info!(target: "hci", "ACL link 0x{handle:03X} to {address:012X}");
                core.prepare_decline(&mut link);
                links.insert(handle, link);
            }
            0x3E if e.len() >= 6 && matches!(e[2], 0x01 | 0x0A | 0x29) && e[3] == 0 => {
                let handle = u16_at(&e, 4) & 0x0FFF;
                let id = core.serial();
                links.insert(handle, Link::new(id, handle, 0, true));
            }
            0x05 if e.len() >= 6 && e[2] == 0 => {
                let handle = u16_at(&e, 3) & 0x0FFF;
                if let Some(sco_address) = core.sco_links.remove(&handle) {
                    log::info!(target: "hci", "call audio link 0x{handle:03X} closed, reason 0x{:02X}", e[5]);
                    let sco = core.has_sco(sco_address);
                    if let Some(acl) = find_link(links, sco_address)
                        && !sco
                    {
                        set_call_audio(acl, false, "call audio link closed");
                    }
                    if core.sco_links.is_empty() {
                        for l in &core.listeners {
                            l.call_audio_ended();
                        }
                    }
                } else if let Some(mut link) = links.remove(&handle) {
                    link.alive = false;
                    // The controller flushed what was still queued for this link; its buffers are free again.
                    core.outstanding -= link.owners.len() as i64;
                    if !link.le {
                        log::info!(target: "hci", "ACL link 0x{handle:03X} to {:012X} closed, reason 0x{:02X}", link.address, e[5]);
                    }
                    core.end_voice_on_link_loss(&mut link);
                    end_channel(&mut link, error::NOT_CONNECTED);
                }
            }
            0x08 | 0x59 if e.len() >= 6 && e[2] == 0 => {
                let handle = u16_at(&e, 3) & 0x0FFF;
                if let Some(link) = links.get_mut(&handle) {
                    let was = link.encrypted;
                    link.encrypted = e[5] != 0;
                    if !was
                        && link.encrypted
                        && let Some(ch) = link.aap.clone()
                        && !ch.request_sent.load(Ordering::Relaxed)
                    {
                        core.connect(link, &ch);
                    }
                    if !was && link.encrypted && link.decline.as_ref().is_some_and(|d| d.step == DeclineStep::Waiting) {
                        core.connect_decline(link);
                    }
                }
            }
            _ => {}
        }
        Some(e)
    }

    fn on_completed_packets(&mut self, mut e: Vec<u8>) -> Option<Vec<u8>> {
        let State { links, core } = self;
        let n = usize::from(e[2]);
        let mut any = false;
        for i in 0..n {
            let o = 3 + (i * 4);
            let handle = u16_at(&e, o) & 0x0FFF;
            let mut count = usize::from(u16_at(&e, o + 2));
            if let Some(link) = links.get_mut(&handle)
                && core.counted(link)
            {
                let mut ours = 0;
                let mut k = 0;
                while k < count
                    && let Some(first) = link.owners.pop_front()
                {
                    if first {
                        ours += 1;
                    }
                    core.outstanding -= 1;
                    k += 1;
                }
                count -= ours;
                e[o + 2..o + 4].copy_from_slice(&(count as u16).to_le_bytes());
            }
            if count > 0 {
                any = true;
            }
        }
        any.then_some(e)
    }

    /// Records the counted packets of one transfer as sent (owner per link, in order) and tracks Windows' PDUs.
    fn record(&mut self, packets: &[u8], ours: bool) {
        let State { links, core } = self;
        for_each_packet(packets, |handle, pb, payload| {
            let Some(link) = links.get_mut(&handle) else { return };
            if core.counted(link) {
                link.owners.push_back(ours);
                core.outstanding += 1;
            }
            if !ours {
                // Track Windows' L2CAP PDU so ours are not sent between its fragments.
                if pb != 1 && payload.len() >= 2 {
                    link.windows_remaining = (4 + i64::from(u16_at(payload, 0)) - payload.len() as i64).max(0);
                } else if pb == 1 {
                    link.windows_remaining = (link.windows_remaining - payload.len() as i64).max(0);
                }
            }
        });
    }

    fn counted(&self, packets: &[u8]) -> usize {
        let mut n = 0;
        for_each_packet(packets, |handle, _, _| {
            if self.links.get(&handle).is_some_and(|l| self.core.counted(l)) {
                n += 1;
            }
        });
        n
    }

    fn ours_outstanding(&self) -> usize {
        self.links.values().map(|l| l.owners.iter().filter(|&&o| o).count()).sum()
    }

    fn owners_text(&self) -> String {
        let mut parts = Vec::new();
        for l in self.links.values() {
            if !l.owners.is_empty() {
                let ours = l.owners.iter().filter(|&&o| o).count();
                parts.push(format!("0x{:03X}: {} ({ours} ours)", l.handle, l.owners.len()));
            }
        }
        parts.join(", ")
    }

    fn fire(&mut self, timer: Timer) {
        match timer {
            Timer::CutDeclineShort { handle, link_id, decline_id, delay_ms } => {
                let State { links, core } = self;
                if let Some(link) = links.get_mut(&handle).filter(|l| l.id == link_id)
                    && let Some(decline) = link.decline.as_ref()
                    && decline.id == decline_id
                    && decline.step != DeclineStep::Closing
                    && !(decline.gateway.is_some() && decline.step == DeclineStep::Open)
                {
                    log::warn!(target: "hfp", "{:012X}: Hands-Free decline not done after {delay_ms} ms (step {:?}): closing it", link.address, decline.step);
                    core.close_decline(link);
                }
            }
            Timer::OwnAvdtpTimeout { handle, link_id, avdtp_id, signal, sent } => self.own_avdtp_timeout(handle, link_id, avdtp_id, signal, sent),
            Timer::OwnAvdtpRetry { handle, link_id, avdtp_id, signal, sent } => self.own_avdtp_retry(handle, link_id, avdtp_id, signal, sent),
            Timer::RecheckGateway { address } => self.check_gateway(address),
            Timer::VoiceTimeout { handle, link_id, voice_id, generation, why } => self.voice_timeout(handle, link_id, voice_id, generation, why),
        }
    }
}

impl Core {
    pub(crate) fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    pub(crate) fn serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    pub(crate) fn schedule(&mut self, delay_ms: u64, timer: Timer) {
        let due = self.now() + delay_ms;
        self.timers.push((due, timer));
    }

    fn raise_trouble(&self, reason: &'static str) {
        for l in &self.listeners {
            let l = l.clone();
            std::thread::spawn(move || l.controller_trouble(reason));
        }
    }

    pub(crate) fn counted(&self, link: &Link) -> bool {
        !link.le || self.le_shared
    }

    pub(crate) fn has_sco(&self, address: u64) -> bool {
        self.sco_links.values().any(|&a| a == address)
    }

    /// Bytes of the current packet needed to decide its route: the ACL header, and for a start
    /// fragment also the L2CAP header and one whole Connection Response, the longest signaling
    /// command noted (20 bytes), or the whole packet if shorter.
    fn acl_header_needed(&self) -> usize {
        if self.acl_head_have < 4 {
            return 4;
        }
        let total = 4 + usize::from(u16_at(&self.acl_head, 2));
        let pb = (self.acl_head[1] >> 4) & 3;
        total.min(if pb != 1 { self.acl_head.len() } else { 4 })
    }

    fn on_command_complete(&mut self, e: &[u8]) {
        let opcode = u16_at(e, 3);
        if opcode == 0x0C03 {
            // Reset on operational firmware: the bulk pipe now carries framed ACL data from a packet boundary.
            self.acl_framed = true;
        } else if opcode == 0x1005 && e.len() >= 11 {
            self.acl_max_length = usize::from(u16_at(e, 6));
            self.acl_buffers = usize::from(u16_at(e, 9));
            log::info!(target: "hci", "controller ACL buffers: {} x {} bytes", self.acl_buffers, self.acl_max_length);
        } else if opcode == 0x1009 && e.len() >= 12 {
            self.local_address = read_address(&e[6..]);
        } else if (opcode == 0x2002 || opcode == 0x2060) && e.len() >= 9 {
            // No LE buffers of its own: LE links use the shared ACL buffers.
            self.le_shared = u16_at(e, 6) == 0 || e[8] == 0;
            log::info!(target: "hci", "controller LE buffers {}", if self.le_shared { "shared with ACL" } else { "separate" });
        } else if opcode == 0x1001 && e.len() >= 14 {
            // HCI version and revision, LMP version, manufacturer, LMP subversion: the subversion
            // identifies the running firmware (a vendor patch or the ROM), so it changes when the
            // controller lost its firmware.
            let mut version = [0; 8];
            version.copy_from_slice(&e[6..14]);
            match self.local_version {
                Some(before) if before != version => {
                    log::warn!(target: "hci", "controller version changed {} -> {}", hex(&before), hex(&version));
                    self.raise_trouble("firmware changed");
                }
                None => log::info!(target: "hci", "controller version {}", hex(&version)),
                _ => {}
            }
            self.local_version = Some(version);
        }
    }

    pub(crate) fn next_cid(&mut self) -> u16 {
        let cid = self.next_cid;
        self.next_cid = if self.next_cid == 0x7FFF { FIRST_CID } else { self.next_cid + 1 };
        cid
    }

    pub(crate) fn connect(&mut self, link: &mut Link, ch: &Arc<AapChannel>) {
        ch.request_sent.store(true, Ordering::Relaxed);
        self.signal(link, Some(ch), 0x02, &cids(AAP_PSM, ch.local_cid), 0);
    }

    /// Responses to the request are routed to `ch`, or by `local_cid` when there is no AAP channel
    /// (the Hands-Free decline). A Disconnection Request names our CID second (DCID, SCID).
    pub(crate) fn signal(&mut self, link: &mut Link, ch: Option<&Arc<AapChannel>>, code: u8, data: &[u8], local_cid: u16) {
        let id = link.next_id;
        link.next_id = if link.next_id == 0xFF { 0xC0 } else { link.next_id + 1 };
        let cid = if code == 0x06 { u16_at(data, 2) } else { ch.map_or(local_cid, |c| c.local_cid) };
        link.ids.insert(id, Request { channel: ch.cloned(), code, cid });
        log::info!(target: "aap", "{:012X}: sending signaling 0x{code:02X} id 0x{id:02X} {}", link.address, hex(data));
        self.send_signaling(link.handle, code, id, data);
    }

    pub(crate) fn send_signaling(&mut self, handle: u16, code: u8, id: u8, data: &[u8]) {
        let mut cmd = Vec::with_capacity(4 + data.len());
        cmd.push(code);
        cmd.push(id);
        cmd.extend_from_slice(&(data.len() as u16).to_le_bytes());
        cmd.extend_from_slice(data);
        self.send_l2cap(handle, 0x0001, &cmd);
    }

    pub(crate) fn send_l2cap(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        let Some(send) = &self.send else { return };
        let mut l2 = Vec::with_capacity(4 + payload.len());
        l2.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        l2.extend_from_slice(&cid.to_le_bytes());
        l2.extend_from_slice(payload);
        let max = self.acl_max_length.max(1);
        let mut fragments = Vec::new();
        for (i, chunk) in l2.chunks(max).enumerate() {
            let pb: u16 = if i == 0 { 0b00 } else { 0b01 };
            let mut acl = Vec::with_capacity(4 + chunk.len());
            acl.extend_from_slice(&(handle | (pb << 12)).to_le_bytes());
            acl.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            acl.extend_from_slice(chunk);
            fragments.push(acl);
        }
        send.send_acl(handle, fragments);
    }

    fn signaling_is_ours(&self, link: &Link, sig: &[u8]) -> bool {
        if sig.len() < 4 {
            return false;
        }
        let code = sig[0];
        let id = sig[1];
        if matches!(code, 0x01 | 0x03 | 0x05 | 0x07) {
            // Windows' identifiers reach our range too: a response is ours only if it answers our
            // request kind with that id and names our CID. A Command Reject names no CID, so the id
            // alone decides.
            let Some(request) = link.ids.get(&id) else { return false };
            if code == 0x01 {
                return true;
            }
            let at = if code == 0x05 { 4 } else { 6 };
            return code == request.code + 1 && sig.len() >= at + 2 && u16_at(sig, at) == request.cid;
        }
        // The AirPods open RFCOMM for Hands-Free while Windows has it off: refused here at once (see refuses_rfcomm).
        if code == 0x02 {
            return sig.len() >= 8 && u16_at(sig, 4) == RFCOMM_PSM && self.refuses_rfcomm(link);
        }
        // Configure_Request and Disconnection_Request name the destination CID first: ours.
        if !(code == 0x04 || code == 0x06) || sig.len() < 6 {
            return false;
        }
        let dcid = u16_at(sig, 4);
        link.aap.as_ref().is_some_and(|c| dcid == c.local_cid) || link.decline.as_ref().is_some_and(|d| dcid == d.local_cid)
    }

    /// Windows answers an RFCOMM channel from the AirPods while their Hands-Free service is off, but
    /// never their first Hands-Free command: the AirPods hold back their settings report until it
    /// times out. Read from Windows' own state each time, so a change in WPods or in Windows'
    /// settings applies at once.
    fn refuses_rfcomm(&self, link: &Link) -> bool {
        link.aap_device && self.registry.hands_free_enabled(self.local_address, link.address) == Some(false)
    }

    fn start_pdu(&mut self, link: &mut Link, l2: &[u8]) {
        if l2.len() < 2 {
            return;
        }
        let total = usize::from(u16_at(l2, 0));
        if let Some(unfinished) = &link.rx_pdu {
            log::info!(target: "acl", "incomplete PDU dropped: {} of {} bytes", link.rx_have, unfinished.len());
        }
        let mut pdu = vec![0; 4 + total];
        let n = l2.len().min(pdu.len());
        pdu[..n].copy_from_slice(&l2[..n]);
        link.rx_have = n;
        let done = n >= pdu.len();
        link.rx_pdu = Some(pdu);
        if done {
            self.deliver_pdu(link);
        }
    }

    fn continue_pdu(&mut self, link: &mut Link, fragment: &[u8]) {
        let Some(pdu) = link.rx_pdu.as_mut() else { return };
        let n = fragment.len().min(pdu.len() - link.rx_have);
        pdu[link.rx_have..link.rx_have + n].copy_from_slice(&fragment[..n]);
        link.rx_have += n;
        if link.rx_have >= pdu.len() {
            self.deliver_pdu(link);
        }
    }

    fn deliver_pdu(&mut self, link: &mut Link) {
        let Some(pdu) = link.rx_pdu.take() else { return };
        let cid = u16_at(&pdu, 2);
        if cid == 0x0001 {
            // Split per command: ours are handled here, Windows' are passed on in a frame of their own.
            let mut windows = Vec::new();
            let mut at = 4;
            while at + 4 <= pdu.len() {
                let end = pdu.len().min(at + 4 + usize::from(u16_at(&pdu, at + 2)));
                let command = &pdu[at..end];
                if self.signaling_is_ours(link, command) {
                    self.on_signaling(link, command);
                } else {
                    self.note_inbound_signaling(link, command);
                    windows.extend_from_slice(command);
                }
                at = end;
            }
            if !windows.is_empty() {
                let mut frame = Vec::with_capacity(8 + windows.len());
                frame.extend_from_slice(&(link.handle | (0b10 << 12)).to_le_bytes());
                frame.extend_from_slice(&((4 + windows.len()) as u16).to_le_bytes());
                frame.extend_from_slice(&(windows.len() as u16).to_le_bytes());
                frame.extend_from_slice(&0x0001u16.to_le_bytes());
                frame.extend_from_slice(&windows);
                self.acl_out.add(frame);
                self.acl_out.end();
            }
        } else if let Some(ch) = link.aap.clone().filter(|c| c.is_open() && cid == c.local_cid) {
            // Audio state: 04 00 04 00 0E 00, source address (6 bytes), state bits; 0x20 = mic streaming over AAP.
            if pdu.len() == 17 && pdu[4] == 0x04 && pdu[6] == 0x04 && pdu[8] == 0x0E && pdu[9] == 0x00 {
                let mic = (pdu[16] & 0x20) != 0;
                if mic != link.mic_reported {
                    link.mic_reported = mic;
                    if !mic {
                        link.mic_changed_at = self.now();
                        self.restart_a2dp_after_mic(link);
                    }
                }
            }
            ch.deliver(&pdu[4..]);
        } else if link.decline.as_ref().is_some_and(|d| cid == d.local_cid) {
            self.on_decline_frame(link, &pdu[4..]);
        } else if link.avdtp.as_ref().is_some_and(|a| cid == a.signal_local) {
            self.on_own_avdtp_answer(link, &pdu[4..]);
        } else {
            log::info!(target: "aap", "dropped PDU cid 0x{cid:04X} ({} bytes): no open channel", pdu.len() - 4);
        }
    }

    /// Only for commands `signaling_is_ours` accepted (at least 4 bytes).
    fn on_signaling(&mut self, link: &mut Link, sig: &[u8]) {
        let code = sig[0];
        let id = sig[1];
        let d = &sig[4..];
        let ch = link.aap.clone();
        log::info!(target: "aap", "{:012X}: signaling 0x{code:02X} id 0x{id:02X} {}", link.address, hex(&d[..d.len().min(12)]));
        let decline_cid = link.decline.as_ref().map(|x| x.local_cid);
        let names_decline = d.len() >= 2 && decline_cid == Some(u16_at(d, 0));
        match code {
            0x03 if d.len() >= 8 => {
                let result = u16_at(d, 4);
                if result == 1 {
                    return; // pending
                }
                let Some(request) = link.ids.remove(&id) else { return };
                if is_decline_request(link, &request) {
                    self.on_decline_connected(link, result, u16_at(d, 0));
                    return;
                }
                let Some(requester) = request.channel.clone() else {
                    if request.code == 0x02 && result == 0 {
                        self.signal(link, None, 0x06, &cids(u16_at(d, 0), request.cid), 0);
                    }
                    return;
                };
                if !ch.as_ref().is_some_and(|c| Arc::ptr_eq(c, &requester)) {
                    // The app gave up before the AirPods answered: close what they opened.
                    if result == 0 {
                        self.signal(link, None, 0x06, &cids(u16_at(d, 0), requester.local_cid), 0);
                    }
                    return;
                }
                let ch = requester;
                if result != 0 {
                    log::warn!(target: "aap", "{:012X}: connection refused, result {result}", link.address);
                    drop_channel(link, &ch);
                    ch.end(error::REFUSED);
                    return;
                }
                let remote = u16_at(d, 0);
                ch.remote_cid.store(remote, Ordering::Relaxed);
                let [r0, r1] = remote.to_le_bytes();
                let [m0, m1] = OUR_MTU.to_le_bytes();
                self.signal(link, Some(&ch), 0x04, &[r0, r1, 0, 0, 0x01, 2, m0, m1], 0);
            }
            0x04 if names_decline => {
                let decline = link.decline.as_mut().expect("decline");
                let [r0, r1] = decline.remote_cid.to_le_bytes();
                decline.remote_configured = true;
                self.send_signaling(link.handle, 0x05, id, &[r0, r1, 0, 0, 0, 0]);
                self.check_decline_open(link);
            }
            0x04 if ch.is_some() => {
                let ch = ch.expect("channel");
                let [r0, r1] = ch.remote_cid().to_le_bytes();
                self.send_signaling(link.handle, 0x05, id, &[r0, r1, 0, 0, 0, 0]);
                ch.remote_configured.store(true, Ordering::Relaxed);
                check_open(link, &ch);
            }
            0x05 if d.len() >= 6 => {
                let result = u16_at(d, 4);
                if result == 4 {
                    return; // pending
                }
                // Only the answer to this channel's own request counts: a late answer for an earlier
                // channel may name the same CID.
                let Some(request) = link.ids.remove(&id) else { return };
                if is_decline_request(link, &request) {
                    if result != 0 {
                        log::warn!(target: "hfp", "{:012X}: Hands-Free decline: configuration refused, result {result}", link.address);
                        self.close_decline(link);
                        return;
                    }
                    link.decline.as_mut().expect("decline").local_configured = true;
                    self.check_decline_open(link);
                    return;
                }
                let Some(ch) = ch else { return };
                if !request.channel.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ch)) {
                    return;
                }
                if result != 0 {
                    log::warn!(target: "aap", "{:012X}: configuration refused, result {result}", link.address);
                    self.signal(link, None, 0x06, &cids(ch.remote_cid(), ch.local_cid), 0);
                    drop_channel(link, &ch);
                    ch.end(error::REFUSED);
                    return;
                }
                ch.local_configured.store(true, Ordering::Relaxed);
                check_open(link, &ch);
            }
            0x06 if names_decline => {
                let decline = link.decline.as_ref().expect("decline");
                let reply = cids(decline.local_cid, decline.remote_cid);
                self.send_signaling(link.handle, 0x07, id, &reply);
                log::info!(target: "hfp", "{:012X}: Hands-Free decline: channel closed by the AirPods", link.address);
                self.stop_voice(link, "Hands-Free closed by the AirPods");
                self.decline_ended(link);
            }
            0x06 if ch.is_some() => {
                let ch = ch.expect("channel");
                self.send_signaling(link.handle, 0x07, id, &cids(ch.local_cid, ch.remote_cid()));
                log::info!(target: "aap", "{:012X}: channel closed by the AirPods", link.address);
                drop_channel(link, &ch);
                ch.end(0);
            }
            0x07 => {
                if let Some(closed) = link.ids.remove(&id)
                    && link.decline.as_ref().is_some_and(|x| x.step == DeclineStep::Closing && closed.cid == x.local_cid)
                {
                    self.decline_ended(link);
                }
            }
            0x01 => {
                let Some(rejected) = link.ids.remove(&id) else { return };
                if let Some(ch) = ch.as_ref().filter(|c| rejected.channel.as_ref().is_some_and(|r| Arc::ptr_eq(r, c)) && !c.is_open()) {
                    log::warn!(target: "aap", "{:012X}: command rejected", link.address);
                    drop_channel(link, ch);
                    ch.end(error::REFUSED);
                } else if is_decline_request(link, &rejected) {
                    log::warn!(target: "hfp", "{:012X}: Hands-Free decline: command rejected", link.address);
                    self.decline_ended(link);
                }
            }
            0x02 if d.len() >= 4 => {
                // refuses_rfcomm said so: "PSM not supported", Windows never sees the request.
                log::info!(target: "hfp", "{:012X}: Hands-Free is off in Windows: the AirPods' RFCOMM channel refused", link.address);
                self.send_signaling(link.handle, 0x03, id, &[0, 0, d[2], d[3], 0x02, 0x00, 0, 0]);
            }
            _ => {}
        }
    }

    /// AirPods whose Hands-Free service is off in Windows never get Hands-Free set up from
    /// Windows, and hold back their settings report until their own attempt times out. A
    /// Hands-Free connection from here ends that wait at once.
    fn prepare_decline(&mut self, link: &mut Link) {
        let (aap, channel) = self.registry.read_services(link.address);
        link.aap_device = aap;
        if !aap || self.registry.hands_free_enabled(self.local_address, link.address) != Some(false) {
            return;
        }
        if channel == 0 {
            log::info!(target: "hfp", "{:012X}: Hands-Free is off in Windows, but no cached Hands-Free channel: not declined", link.address);
            return;
        }
        let hd = (self.hd_voice_on)(link.address);
        let id = self.serial();
        let cid = self.next_cid();
        link.decline = Some(HandsFreeDecline::new(id, cid, channel, hd.then(HandsFreeAg::new)));
        if hd {
            log::info!(target: "hfp", "{:012X}: HD voice: running Hands-Free on RFCOMM channel {channel} once encrypted", link.address);
        } else {
            log::info!(target: "hfp", "{:012X}: Hands-Free is off in Windows: declining it on RFCOMM channel {channel} once encrypted", link.address);
        }
    }

    pub(crate) fn connect_decline(&mut self, link: &mut Link) {
        let Some(decline) = link.decline.as_mut() else { return };
        decline.step = DeclineStep::Connecting;
        let (cid, decline_id) = (decline.local_cid, decline.id);
        self.signal(link, None, 0x02, &cids(RFCOMM_PSM, cid), cid);
        self.schedule(DECLINE_TIMEOUT_MS, Timer::CutDeclineShort { handle: link.handle, link_id: link.id, decline_id, delay_ms: DECLINE_TIMEOUT_MS });
    }

    fn on_decline_connected(&mut self, link: &mut Link, result: u16, remote_cid: u16) {
        if result != 0 {
            log::info!(target: "hfp", "{:012X}: Hands-Free decline: the AirPods refused the RFCOMM channel, result {result}", link.address);
            // Refused while the AirPods open their own RFCOMM channel (refused in turn): ours again after a pause.
            self.decline_ended(link);
            return;
        }
        let decline = link.decline.as_mut().expect("decline");
        decline.remote_cid = remote_cid;
        let local = decline.local_cid;
        let [r0, r1] = remote_cid.to_le_bytes();
        self.signal(link, None, 0x04, &[r0, r1, 0, 0], local);
    }

    fn check_decline_open(&mut self, link: &mut Link) {
        let Some(decline) = link.decline.as_mut() else { return };
        if decline.remote_configured && decline.local_configured && decline.step == DeclineStep::Connecting {
            decline.step = DeclineStep::Mux;
            let remote = decline.remote_cid;
            self.send_l2cap(link.handle, remote, &rfcomm::command(0, rfcomm::SABM));
        }
    }

    /// Multiplexer up, PN, Hands-Free DLC up, Modem Status, then the AirPods' first AT command
    /// (AT+BRSF) gets ERROR and everything is closed again (also without one within
    /// SILENT_TIMEOUT_MS); with HD voice our gateway answers instead.
    fn on_decline_frame(&mut self, link: &mut Link, frame: &[u8]) {
        use rfcomm::{DISC, DM, PN_TYPE, SABM, UA, UIH};
        let Some(p) = rfcomm::try_parse(frame) else { return };
        let (dlci, control, info) = (p.dlci, p.control, p.info);
        let (handle, link_id, address) = (link.handle, link.id, link.address);
        let Some(d) = link.decline.as_mut() else { return };
        // Frame kind and size only, never the content (our Hands-Free gateway logs its AT commands).
        if d.gateway.is_none() || dlci != d.dlci || control != UIH {
            log::info!(target: "hfp", "{address:012X}: RFCOMM in: DLC {dlci}, control 0x{control:02X}, {} bytes, step {:?}", info.len(), d.step);
        }
        if dlci == d.dlci {
            d.remote_credits += i32::from(rfcomm::credits(frame));
        }
        let (own, step, remote, gateway, decline_id) = (d.dlci, d.step, d.remote_cid, d.gateway.is_some(), d.id);
        if control == UA && dlci == 0 && step == DeclineStep::Mux {
            d.step = DeclineStep::Pn;
            self.send_l2cap(handle, remote, &rfcomm::parameter_negotiation(own));
        } else if control == UIH && dlci == 0 && step == DeclineStep::Pn && !info.is_empty() && info[0] >> 2 == PN_TYPE && (info[0] & 0x02) == 0 {
            // The PN answer's last byte: the credits the AirPods give us.
            d.remote_credits = if info.len() >= 10 { i32::from(info[9]) } else { 0 };
            d.step = DeclineStep::Dlc;
            self.send_l2cap(handle, remote, &rfcomm::command(own, SABM));
        } else if control == UA && dlci == own && step == DeclineStep::Dlc {
            d.step = DeclineStep::Open;
            self.send_l2cap(handle, remote, &rfcomm::modem_status(own));
            if !gateway {
                self.schedule(SILENT_TIMEOUT_MS, Timer::CutDeclineShort { handle, link_id, decline_id, delay_ms: SILENT_TIMEOUT_MS });
            }
        } else if control == UIH && dlci == own && step == DeclineStep::Open && !info.is_empty() && gateway {
            self.on_gateway_data(link, info);
        } else if (control == UA || control == DM) && dlci == own && matches!(step, DeclineStep::Dlc | DeclineStep::ClosingDlc) {
            d.step = DeclineStep::ClosingMux;
            self.send_l2cap(handle, remote, &rfcomm::command(0, DISC));
        } else if (control == UA || control == DM) && dlci == 0 && matches!(step, DeclineStep::Mux | DeclineStep::ClosingMux) {
            self.close_decline(link);
        } else if control == DISC {
            self.send_l2cap(handle, remote, &rfcomm::response(dlci, UA));
            if dlci == 0 {
                self.close_decline(link);
            } else if dlci == own && step == DeclineStep::Open {
                if let Some(d) = link.decline.as_mut() {
                    d.step = DeclineStep::ClosingMux;
                }
                self.send_l2cap(handle, remote, &rfcomm::command(0, DISC));
            }
        } else if control == UIH && dlci == 0 && !info.is_empty() && (info[0] & 0x02) != 0 {
            // A multiplexer command (Modem Status and the like): answered with the same values.
            let mut answer = info.to_vec();
            answer[0] &= 0xFD;
            self.send_l2cap(handle, remote, &rfcomm::data(0, &answer));
        } else if control == UIH && dlci == own && step == DeclineStep::Open && !info.is_empty() {
            log::info!(target: "hfp", "{address:012X}: Hands-Free decline: first command ({} bytes) answered ERROR, closing", info.len());
            self.send_l2cap(handle, remote, &rfcomm::data(own, AT_ERROR));
            d.step = DeclineStep::ClosingDlc;
            self.send_l2cap(handle, remote, &rfcomm::command(own, DISC));
        }
    }

    /// `link.decline` stays until the AirPods answer the Disconnection Request (0x07), so their late
    /// frames still land here.
    pub(crate) fn close_decline(&mut self, link: &mut Link) {
        if link.decline.as_ref().is_none_or(|d| d.step == DeclineStep::Closing) {
            return;
        }
        self.stop_voice(link, "Hands-Free closing");
        log::info!(target: "hfp", "{:012X}: Hands-Free decline: closing the RFCOMM channel", link.address);
        let Some(decline) = link.decline.as_mut() else { return };
        decline.step = DeclineStep::Closing;
        if decline.remote_cid == 0 {
            self.decline_ended(link);
            return;
        }
        let data = cids(decline.remote_cid, decline.local_cid);
        self.signal(link, None, 0x06, &data, 0);
    }

    /// Windows' call audio setup must not reach the AirPods while their mic streams over AAP or
    /// within MIC_SETTLE_MS of its last START or STOP: they refuse it or drop the link. True when
    /// the setup is held (see `call_audio_held`).
    fn hold_for_mic(&mut self, link: &mut Link) -> bool {
        let now = self.now();
        if link.mic_streaming || link.mic_reported {
            self.stop_mic(link, now);
        }
        if !link.mic_reported && (link.mic_changed_at == 0 || now.saturating_sub(link.mic_changed_at) >= MIC_SETTLE_MS) {
            return false;
        }
        self.held_call_audio = Some(HeldCallAudio { handle: link.handle, link_id: link.id, address: link.address });
        self.held_since = now;
        log::info!(target: "hci", "{:012X}: call audio setup held until the mic is off", link.address);
        true
    }

    fn stop_mic(&mut self, link: &mut Link, now: u64) {
        let Some(ch) = link.aap.clone().filter(|c| c.is_open()) else { return };
        log::info!(
            target: "aap",
            "{:012X}: mic STOP before call audio setup{}",
            link.address,
            if link.mic_reported { " (the AirPods report the mic on)" } else { "" }
        );
        self.send_l2cap(link.handle, ch.remote_cid(), &STOP_MICROPHONE);
        link.mic_streaming = false;
        link.mic_changed_at = now;
        link.mic_stop_sent_at = now;
    }

    fn log_event(&mut self, e: &[u8]) {
        let now = self.now();
        log_event(&mut self.repeats, now, e);
    }
}

/// LE_Set_Scan_Parameters and LE_Set_Extended_Scan_Parameters (one set per PHY) listen at least
/// [`LE_SCAN_SHARE`] of each interval.
fn widen_le_scan(command: &mut [u8]) {
    if command.len() < 3 {
        return;
    }
    // Scan times count 0.625 ms slots.
    let ms = |slots: u16| u32::from(slots) * 5 / 8;
    let sets: Vec<usize> = match u16_at(command, 0) {
        0x200B => vec![4],
        0x2041 if command.len() >= 6 => (0..command[5].count_ones() as usize).map(|i| 7 + i * 5).collect(),
        _ => return,
    };
    for at in sets {
        if command.len() < at + 4 {
            return;
        }
        let interval = u16_at(command, at);
        let window = u16_at(command, at + 2);
        let least = interval / LE_SCAN_SHARE;
        if window < least {
            command[at + 2..at + 4].copy_from_slice(&least.to_le_bytes());
            log::info!(target: "hci", "LE scan window {} -> {} ms (interval {} ms)", ms(window), ms(least), ms(interval));
        }
    }
}

/// Windows hands advert filtering to the controller when the Microsoft extension offers it: it then
/// scans only for known devices and leaves the rest to the controller's monitors. The RZ608 offers
/// monitors but refuses every one (status 7, memory full), so no advert reached Windows and the
/// AirPods case never showed. With the feature hidden from Windows' Read_Supported_Features, Windows
/// scans for every advert and filters them itself.
fn hide_advert_monitors(mut e: Vec<u8>) -> Vec<u8> {
    // Command_Complete: opcode, status 0, subcommand 0x00 (read features), 8 bytes of features.
    if e.len() >= 15 && e[0] == 0x0E && u16_at(&e, 3) == MSFT_OPCODE && e[5] == 0 && e[6] == 0x00 {
        let features = u64::from_le_bytes(e[7..15].try_into().unwrap());
        if features & MSFT_ADVERT_MONITORS != 0 {
            e[7..15].copy_from_slice(&(features & !MSFT_ADVERT_MONITORS).to_le_bytes());
            log::info!(target: "hci", "Microsoft extension: advert monitors hidden from Windows (features 0x{features:X})");
        }
    }
    e
}

/// Calls `f` for each AirPods proximity advert in an LE Advertising Report or a complete LE Extended
/// Advertising Report: Apple's manufacturer data (company 0x004C) of type 0x07, after the company ID.
fn for_each_proximity_advert(e: &[u8], mut f: impl FnMut(u64, u8, i16, &[u8])) {
    if e.len() < 4 || e[0] != 0x3E {
        return;
    }
    // Event type, address type, address before the data length; extended reports add PHYs, SID,
    // TX power, RSSI, periodic interval and the direct address, and carry the RSSI before the data.
    let (head, extended) = match e[2] {
        0x02 => (9, false),
        0x0D => (24, true),
        _ => return,
    };
    let mut at = 4;
    for _ in 0..e[3] {
        let Some(&length) = e.get(at + head - 1) else { return };
        let start = at + head;
        let end = start + usize::from(length);
        let next = if extended { end } else { end + 1 };
        if next > e.len() {
            return;
        }
        let address_type = e[at + if extended { 2 } else { 1 }];
        let address_at = at + if extended { 3 } else { 2 };
        let rssi = e[if extended { at + 13 } else { end }] as i8;
        // Extended: bits 5-6 of the event type say whether more data follows (0 = complete).
        let complete = !extended || (e[at] >> 5) & 3 == 0;
        if complete && address_type != 0xFF {
            let mut address = [0u8; 8];
            address[..6].copy_from_slice(&e[address_at..address_at + 6]);
            let address = u64::from_le_bytes(address);
            let mut ad = &e[start..end];
            while let [len, rest @ ..] = ad {
                let len = usize::from(*len);
                if len == 0 || len > rest.len() {
                    break;
                }
                let (field, tail) = rest.split_at(len);
                if let [0xFF, 0x4C, 0x00, data @ ..] = field
                    && data.first() == Some(&0x07)
                {
                    f(address, address_type & 1, i16::from(rssi), data);
                }
                ad = tail;
            }
        }
        at = next;
    }
}

/// Skips advertising reports and Number_Of_Completed_Packets. Failed commands and link events
/// (connection, disconnection, encryption, hardware error, role change, call audio) always log;
/// the rest via `first_of_kind`. Events and answers carrying a key or secret are logged by code only.
fn log_event(repeats: &mut Repeats, now: u64, e: &[u8]) {
    if e[0] == 0x13 {
        return;
    }
    if e[0] == 0x3E && e.len() >= 3 && matches!(e[2], 0x02 | 0x0B | 0x0D) {
        // Counted only, in the per-minute summary: the case popup needs them to reach Windows.
        if repeats.first_of_kind("LE advertising reports", now) {
            log::info!(target: "hci", "LE advertising reports arrive from the radio");
        }
        // Manufacturer data of Apple (0x004C), type proximity pairing (0x07): an AirPods case.
        if e.windows(4).any(|w| w == [0xFF, 0x4C, 0x00, 0x07]) && repeats.first_of_kind("LE adverts of AirPods cases", now) {
            log::info!(target: "hci", "LE adverts of AirPods cases arrive from the radio");
        }
        return;
    }
    // Return_Link_Keys, Link_Key_Notification, LE Generate_DHKey_Complete.
    let secret = e[0] == 0x15 || e[0] == 0x18 || (e[0] == 0x3E && e.len() >= 3 && e[2] == 0x09);
    if e[0] == 0x0E && e.len() >= 6 {
        let opcode = u16_at(e, 3);
        if e[5] != 0 || repeats.first_of_kind(&format!("command complete 0x{opcode:04X}"), now) {
            let parameters = if answer_carries_secret(opcode) { "(return parameters not logged)".into() } else { hex(&e[6..e.len().min(6 + 32)]) };
            log::info!(target: "hci", "command complete 0x{opcode:04X} status {} {parameters}", e[5]);
        }
    } else if e[0] == 0x0F && e.len() >= 6 {
        let opcode = u16_at(e, 4);
        if e[2] != 0 || repeats.first_of_kind(&format!("command status 0x{opcode:04X}"), now) {
            log::info!(target: "hci", "command status 0x{opcode:04X} status {}", e[2]);
        }
    } else {
        let code = if e[0] == 0x3E && e.len() >= 3 { format!("event 0x{:02X}/{:02X}", e[0], e[2]) } else { format!("event 0x{:02X}", e[0]) };
        if matches!(e[0], 0x03 | 0x05 | 0x08 | 0x10 | 0x12 | 0x2C | 0x30) || repeats.first_of_kind(&code, now) {
            let parameters = if secret { "(parameters not logged: they carry a key)".into() } else { hex(&e[2.min(e.len())..e.len().min(2 + 32)]) };
            log::info!(target: "hci", "{code} {parameters}");
        }
    }
}

/// Count per command or event kind since the last per-minute summary.
struct Repeats {
    counts: HashMap<String, u32>,
    since: u64,
}

impl Repeats {
    /// True for the first command or event of its kind; later ones are only counted, as one line
    /// per kind at most once a minute.
    fn first_of_kind(&mut self, kind: &str, now: u64) -> bool {
        let elapsed = now.saturating_sub(self.since);
        if elapsed >= 60_000 {
            for (key, count) in &mut self.counts {
                if *count > 0 {
                    log::info!(target: "hci", "{key} x{count} in the last {} s", elapsed / 1000);
                    *count = 0;
                }
            }
            self.since += elapsed;
        }
        match self.counts.get_mut(kind) {
            None => {
                self.counts.insert(kind.to_owned(), 0);
                true
            }
            Some(count) => {
                *count += 1;
                false
            }
        }
    }
}

/// Tells the app that call audio (Hands-Free) starts or ended on the link, so it stops the
/// AirPods' mic stream before the call audio link is up: both at once make the controller fail.
fn set_call_audio(link: &mut Link, on: bool, why: &str) {
    if link.call_audio == on {
        return;
    }
    link.call_audio = on;
    log::info!(target: "hci", "{:012X}: call audio {} ({why})", link.address, if on { "starting" } else { "ended" });
    if let Some(ch) = link.aap.as_ref().filter(|c| c.is_open()) {
        ch.send_call_audio(on);
    }
}

fn check_open(link: &Link, ch: &AapChannel) {
    if ch.remote_configured.load(Ordering::Relaxed) && ch.local_configured.load(Ordering::Relaxed) && !ch.is_open() {
        ch.is_open.store(true, Ordering::Relaxed);
        ch.try_set_opened(0);
        if link.call_audio {
            ch.send_call_audio(true);
        }
    }
}

pub(crate) fn drop_channel(link: &mut Link, ch: &Arc<AapChannel>) {
    if link.has_aap(ch) {
        // Without a channel the AirPods mic cannot stream here, and its last report would hold call audio setups.
        link.aap = None;
        link.mic_streaming = false;
        link.mic_reported = false;
    }
    ch.is_open.store(false, Ordering::Relaxed);
}

fn end_channel(link: &mut Link, error: u32) {
    if let Some(ch) = link.aap.clone() {
        drop_channel(link, &ch);
        ch.end(error);
    }
}

pub(crate) fn is_decline_request(link: &Link, request: &Request) -> bool {
    request.channel.is_none() && link.decline.as_ref().is_some_and(|d| request.cid == d.local_cid)
}

pub(crate) fn find_link(links: &mut HashMap<u16, Link>, address: u64) -> Option<&mut Link> {
    links.values_mut().find(|l| !l.le && l.address == address)
}

/// The channel's link, if it is still the one the channel was opened on.
pub(crate) fn channel_link<'a>(links: &'a mut HashMap<u16, Link>, ch: &AapChannel) -> Option<&'a mut Link> {
    links.get_mut(&ch.link_handle).filter(|l| l.id == ch.link_id)
}

/// A signaling frame longer than its first command holds several; while we have a channel or
/// requests on the link, it is taken whole and split per command.
fn has_several_commands(head: &[u8]) -> bool {
    head.len() >= 12 && usize::from(u16_at(head, 4)) > 4 + usize::from(u16_at(head, 10))
}

/// The app's AAP 0x58 mic START (true) or STOP (false), else `None`.
fn mic_command(p: &[u8]) -> Option<bool> {
    if p.len() >= 9 && p[0] == 0x04 && p[2] == 0x04 && p[4] == 0x58 && p[5] == 0x00 && p[6] == 0x00 {
        match p[8] {
            0x09 => Some(true),
            0x02 => Some(false),
            _ => None,
        }
    } else {
        None
    }
}

/// Commands whose parameters hold a key: Link_Key / PIN_Code request replies,
/// Remote_OOB_(Extended_)Data request replies, LE_Encrypt, LE_Enable_Encryption,
/// LE_Long_Term_Key_Request_Reply, LE_Add_Device_To_Resolving_List (IRKs).
fn carries_key(opcode: u16) -> bool {
    matches!(opcode, 0x040B | 0x040D | 0x0430 | 0x0445 | 0x2017 | 0x2019 | 0x201A | 0x2027)
}

/// Command answers with secrets: Read_Local_OOB_(Extended_)Data (pairing values), LE_Encrypt, LE_Rand.
fn answer_carries_secret(opcode: u16) -> bool {
    matches!(opcode, 0x0C57 | 0x0C7D | 0x2017 | 0x2018)
}

pub(crate) fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

/// BD_ADDR as HCI sends it: 6 bytes, least significant first.
pub(crate) fn read_address(b: &[u8]) -> u64 {
    (0..6).fold(0, |a, i| a | (u64::from(b[i]) << (8 * i)))
}

pub(crate) fn cids(a: u16, b: u16) -> [u8; 4] {
    let [a0, a1] = a.to_le_bytes();
    let [b0, b1] = b.to_le_bytes();
    [a0, a1, b0, b1]
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// Calls `action(handle, pb, payload)` for each HCI ACL packet of one transfer.
pub(crate) fn for_each_packet(data: &[u8], mut action: impl FnMut(u16, u8, &[u8])) {
    let mut at = 0;
    while at + 4 <= data.len() {
        let header = u16_at(data, at);
        let length = usize::from(u16_at(data, at + 2));
        let end = data.len().min(at + 4 + length);
        action(header & 0x0FFF, ((header >> 12) & 3) as u8, &data[at + 4..end]);
        at += 4 + length;
    }
}

/// Bytes waiting for Windows' IN requests. An empty chunk marks a packet end, so one transfer
/// never carries two packets, as with a real controller (Windows' stack relies on it).
#[derive(Default)]
pub(crate) struct ByteQueue {
    chunks: VecDeque<Vec<u8>>,
    offset: usize,
}

impl ByteQueue {
    pub(crate) fn add(&mut self, chunk: Vec<u8>) {
        if !chunk.is_empty() {
            self.chunks.push_back(chunk);
        }
    }

    pub(crate) fn end(&mut self) {
        self.chunks.push_back(Vec::new());
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.offset = 0;
    }

    /// Puts bytes of a cancelled `take` back in front, with the packet end it passed.
    pub(crate) fn put_back(&mut self, data: Vec<u8>, ended: bool) {
        let mut rest: Vec<Vec<u8>> = Vec::new();
        while let Some(c) = self.chunks.pop_front() {
            if rest.is_empty() && self.offset > 0 {
                rest.push(c[self.offset..].to_vec());
            } else {
                rest.push(c);
            }
        }
        self.offset = 0;
        self.chunks.push_back(data);
        if ended {
            self.chunks.push_back(Vec::new());
        }
        self.chunks.extend(rest);
    }

    /// Moves queued bytes into `dest`, stopping at a packet end: (bytes moved, a packet ended there).
    pub(crate) fn take(&mut self, dest: &mut [u8]) -> (usize, bool) {
        let mut n = 0;
        while n < dest.len() {
            let Some(c) = self.chunks.front() else { break };
            if c.is_empty() {
                self.chunks.pop_front();
                if n > 0 {
                    return (n, true);
                }
                continue;
            }
            let k = (c.len() - self.offset).min(dest.len() - n);
            dest[n..n + k].copy_from_slice(&c[self.offset..self.offset + k]);
            n += k;
            self.offset += k;
            if self.offset == c.len() {
                self.chunks.pop_front();
                self.offset = 0;
            }
        }
        (n, false)
    }
}

/// One AAP channel per app connection; its messages are framed pipe messages for the app, read by
/// one dedicated writer thread (no thread pool hop between the radio and the app).
pub struct AapChannel {
    link_handle: u16,
    link_id: u64,
    pub local_cid: u16,
    remote_cid: AtomicU16,
    request_sent: AtomicBool,
    remote_configured: AtomicBool,
    local_configured: AtomicBool,
    is_open: AtomicBool,
    opened: Mutex<Option<u32>>,
    opened_changed: Condvar,
    messages: Mutex<Messages>,
    message_added: Condvar,
    queued_audio: AtomicI64,
    dropped_audio: AtomicI64,
    queued_voice: AtomicI64,
    dropped_voice: AtomicI64,
    downlink: Mutex<Downlink>,
}

#[derive(Default)]
struct Messages {
    queue: VecDeque<Vec<u8>>,
    done: bool,
}

/// Mic audio queued for the app is capped (~30 ms per packet): an app slower than real time gets
/// dropped audio instead of an ever-growing delay. Control packets always pass.
const MAX_QUEUED_AUDIO: i64 = 4;
/// HD voice uplink queued for the app is capped like the AAP mic audio.
const MAX_QUEUED_VOICE: i64 = 16;
/// HD voice downlink from the app, and the silent unit sent when it runs dry. At most ~60 ms wait
/// (oldest dropped), so a sender running ahead of the link never adds delay.
const DOWNLINK_PACKETS: usize = 8;
const CVSD_MAX_DOWNLINK: usize = 60 * 16;
const H2_SEQUENCE: [u8; 4] = [0x08, 0x38, 0xC8, 0xF8];

struct Downlink {
    max: usize,
    data: VecDeque<u8>,
    silence: Option<Vec<u8>>,
    silent_fills: i64,
    overflow_bytes: i64,
    /// HFP codec of the voice link while it is up.
    codec: i32,
    sequence: u8,
    h2: usize,
}

impl Downlink {
    /// Our own sequence numbers on outgoing data: mSBC's H2 header per 60-byte packet, the
    /// [sequence][length] units of Apple's codecs; CVSD PCM stays as it is.
    fn stamp(&mut self, units: &mut [u8]) {
        if self.codec == 2 {
            let mut at = 0;
            while at + 1 < units.len() {
                units[at + 1] = H2_SEQUENCE[self.h2];
                self.h2 = (self.h2 + 1) % H2_SEQUENCE.len();
                at += 60;
            }
            return;
        }
        if self.codec == 1 {
            return;
        }
        let mut unit = 0;
        while unit + 2 <= units.len() && units[unit + 1] > 0 && unit + 2 + usize::from(units[unit + 1]) <= units.len() {
            units[unit] = self.sequence;
            self.sequence = self.sequence.wrapping_add(1);
            unit += 2 + usize::from(units[unit + 1]);
        }
    }
}

impl AapChannel {
    fn new(link_handle: u16, link_id: u64, local_cid: u16) -> Self {
        Self {
            link_handle,
            link_id,
            local_cid,
            remote_cid: AtomicU16::new(0),
            request_sent: AtomicBool::new(false),
            remote_configured: AtomicBool::new(false),
            local_configured: AtomicBool::new(false),
            is_open: AtomicBool::new(false),
            opened: Mutex::new(None),
            opened_changed: Condvar::new(),
            messages: Mutex::new(Messages::default()),
            message_added: Condvar::new(),
            queued_audio: AtomicI64::new(0),
            dropped_audio: AtomicI64::new(0),
            queued_voice: AtomicI64::new(0),
            dropped_voice: AtomicI64::new(0),
            downlink: Mutex::new(Downlink {
                max: DOWNLINK_PACKETS * 60,
                data: VecDeque::new(),
                silence: None,
                silent_fills: 0,
                overflow_bytes: 0,
                codec: 0,
                sequence: 0,
                h2: 0,
            }),
        }
    }

    pub fn remote_cid(&self) -> u16 {
        self.remote_cid.load(Ordering::Relaxed)
    }

    pub fn is_open(&self) -> bool {
        self.is_open.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    /// The open's result once there is one (0 open, else an error).
    pub fn open_result(&self) -> Option<u32> {
        *self.opened.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn try_set_opened(&self, result: u32) -> bool {
        let mut opened = self.opened.lock().unwrap_or_else(PoisonError::into_inner);
        if opened.is_some() {
            return false;
        }
        *opened = Some(result);
        self.opened_changed.notify_all();
        true
    }

    /// The next message for the app, waiting for one; `None` once the channel ended and all were taken.
    pub fn next_message(&self) -> Option<Vec<u8>> {
        let mut m = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(message) = m.queue.pop_front() {
                return Some(message);
            }
            if m.done {
                return None;
            }
            m = self.message_added.wait(m).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The next message for the app if one is queued.
    #[cfg(test)]
    pub fn try_message(&self) -> Option<Vec<u8>> {
        self.messages.lock().unwrap_or_else(PoisonError::into_inner).queue.pop_front()
    }

    /// No more messages will be added.
    #[cfg(test)]
    pub fn is_completed(&self) -> bool {
        self.messages.lock().unwrap_or_else(PoisonError::into_inner).done
    }

    pub(crate) fn deliver(&self, packet: &[u8]) {
        let audio = is_audio(packet);
        if audio && self.queued_audio.fetch_add(1, Ordering::SeqCst) + 1 > MAX_QUEUED_AUDIO {
            self.queued_audio.fetch_sub(1, Ordering::SeqCst);
            let dropped = self.dropped_audio.fetch_add(1, Ordering::SeqCst) + 1;
            if dropped == 1 || dropped % 100 == 0 {
                log::warn!(target: "aap", "the app reads the mic slower than real time: {dropped} audio packets dropped so far");
            }
            return;
        }
        let mut m = Vec::with_capacity(1 + packet.len());
        m.push(msg::DATA);
        m.extend_from_slice(packet);
        self.post(m);
    }

    /// Queues the call audio (Hands-Free) state of the channel's link for the app.
    pub(crate) fn send_call_audio(&self, on: bool) {
        self.post(vec![msg::CALL_AUDIO, u8::from(on)]);
    }

    pub(crate) fn send_voice_state(&self, state: u8, codec: i32, slots: u8, rx_length: u16, tx_length: u16) {
        let mut m = vec![msg::VOICE_STATE, state];
        m.extend_from_slice(&(codec as u16).to_le_bytes());
        m.push(slots);
        m.extend_from_slice(&rx_length.to_le_bytes());
        m.extend_from_slice(&tx_length.to_le_bytes());
        {
            let mut d = self.downlink.lock().unwrap_or_else(PoisonError::into_inner);
            d.codec = if state == 1 { codec } else { 0 };
            d.max = if codec == 1 { CVSD_MAX_DOWNLINK } else { DOWNLINK_PACKETS * usize::from(tx_length).max(60) };
            if state != 1 {
                d.data.clear();
                d.silence = None;
                log::info!(target: "hfp", "downlink: {} packets filled with silence, {} bytes dropped (queue full)", d.silent_fills, d.overflow_bytes);
                d.silent_fills = 0;
                d.overflow_bytes = 0;
            }
        }
        self.post(m);
    }

    pub(crate) fn send_voice_data(&self, payload: &[u8]) {
        if self.queued_voice.fetch_add(1, Ordering::SeqCst) + 1 > MAX_QUEUED_VOICE {
            self.queued_voice.fetch_sub(1, Ordering::SeqCst);
            let dropped = self.dropped_voice.fetch_add(1, Ordering::SeqCst) + 1;
            if dropped == 1 || dropped % 100 == 0 {
                log::warn!(target: "hfp", "the app reads the voice link slower than real time: {dropped} messages dropped so far");
            }
            return;
        }
        let mut m = Vec::with_capacity(1 + payload.len());
        m.push(msg::VOICE_DATA);
        m.extend_from_slice(payload);
        self.post(m);
    }

    /// Queues downlink data from the app; it must start and end on unit boundaries of the link's framing.
    pub(crate) fn add_downlink(&self, data: &[u8]) {
        let mut units = data.to_vec();
        let mut d = self.downlink.lock().unwrap_or_else(PoisonError::into_inner);
        if d.codec == 0 {
            // No link up: what the app still sends for one that ended never goes out on the next.
            return;
        }
        d.stamp(&mut units);
        d.data.extend(units);
        if d.data.len() > d.max {
            // Whole units only (the silent unit's length), so the stream stays aligned to its framing.
            let unit = d.silence.as_ref().map_or(1, Vec::len).max(1);
            let excess = d.data.len() - d.max;
            let drop = d.data.len().min(excess.div_ceil(unit) * unit);
            d.data.drain(..drop);
            d.overflow_bytes += drop as i64;
        }
    }

    pub(crate) fn set_silence(&self, unit: &[u8]) {
        self.downlink.lock().unwrap_or_else(PoisonError::into_inner).silence = (!unit.is_empty()).then(|| unit.to_vec());
    }

    /// The next `length` downlink bytes; silent units (else zeros) where the app sent none.
    pub(crate) fn take_downlink(&self, length: usize) -> Vec<u8> {
        let mut d = self.downlink.lock().unwrap_or_else(PoisonError::into_inner);
        if d.data.len() < length && d.silence.is_some() {
            d.silent_fills += 1;
        }
        while d.data.len() < length
            && let Some(silence) = d.silence.clone()
        {
            let mut unit = silence;
            d.stamp(&mut unit);
            d.data.extend(unit);
        }
        let mut packet = vec![0; length];
        let n = length.min(d.data.len());
        for (p, b) in packet.iter_mut().zip(d.data.drain(..n)) {
            *p = b;
        }
        packet
    }

    fn post(&self, message: Vec<u8>) {
        let mut m = self.messages.lock().unwrap_or_else(PoisonError::into_inner);
        // Ignored once the channel ended.
        if !m.done {
            m.queue.push_back(message);
            self.message_added.notify_all();
        }
    }

    fn complete(&self) {
        self.messages.lock().unwrap_or_else(PoisonError::into_inner).done = true;
        self.message_added.notify_all();
    }

    /// A message from [`Self::next_message`] reached the app's pipe.
    pub fn sent(&self, message: &[u8]) {
        if message.len() > 1 && message[0] == msg::DATA && is_audio(&message[1..]) {
            self.queued_audio.fetch_sub(1, Ordering::SeqCst);
        } else if !message.is_empty() && message[0] == msg::VOICE_DATA {
            self.queued_voice.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Ends the channel: an open fails with `error`, an open channel reports it to the app.
    pub(crate) fn end(&self, error: u32) {
        if self.try_set_opened(if error == 0 { error::NOT_CONNECTED } else { error }) {
            self.complete();
            return;
        }
        let mut m = vec![msg::ENDED];
        m.extend_from_slice(&error.to_le_bytes());
        self.post(m);
        self.complete();
    }
}

/// AAP 0x58 inbound mic audio: 04 00 04 00 58 00 01 00 ...
fn is_audio(p: &[u8]) -> bool {
    p.len() >= 8 && p[0] == 0x04 && p[2] == 0x04 && p[4] == 0x58 && p[5] == 0x00 && p[6] == 0x01
}

/// A proxy wired to fakes: clock, radio, registry, listener; the controller has been reset.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    pub(crate) const HANDLE: u16 = 0x000B;
    pub(crate) const ADDRESS: u64 = 0x1122_3344_5566;
    pub(crate) const ADDR: [u8; 6] = [0x66, 0x55, 0x44, 0x33, 0x22, 0x11];
    /// The AirPods' end of our AAP channel.
    pub(crate) const REMOTE: u16 = 0x0041;

    pub(crate) struct FakeClock(pub(crate) AtomicU64);

    impl Clock for FakeClock {
        fn now_ms(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    pub(crate) struct Radio {
        pub(crate) acl: Mutex<Vec<(u16, Vec<Vec<u8>>)>>,
        pub(crate) commands: Mutex<Vec<Vec<u8>>>,
    }

    impl AclSender for Radio {
        fn send_acl(&self, handle: u16, fragments: Vec<Vec<u8>>) {
            self.acl.lock().unwrap().push((handle, fragments));
        }
    }

    impl CommandSender for Radio {
        fn send_command(&self, command: Vec<u8>) {
            self.commands.lock().unwrap().push(command);
        }
    }

    pub(crate) struct Registry {
        pub(crate) hands_free: Mutex<Option<bool>>,
        pub(crate) services: Mutex<(bool, u8)>,
    }

    impl BluetoothRegistry for Registry {
        fn hands_free_enabled(&self, _radio: u64, _device: u64) -> Option<bool> {
            *self.hands_free.lock().unwrap()
        }
        fn read_services(&self, _device: u64) -> (bool, u8) {
            *self.services.lock().unwrap()
        }
    }

    #[derive(Default)]
    pub(crate) struct Events {
        pub(crate) started: AtomicUsize,
        pub(crate) ended: AtomicUsize,
        pub(crate) voice: Mutex<Vec<Option<VoiceLinkInfo>>>,
        pub(crate) trouble: Mutex<Vec<String>>,
    }

    impl ProxyListener for Events {
        fn controller_trouble(&self, reason: &str) {
            self.trouble.lock().unwrap().push(reason.to_owned());
        }
        fn call_audio_started(&self) {
            self.started.fetch_add(1, Ordering::SeqCst);
        }
        fn call_audio_ended(&self) {
            self.ended.fetch_add(1, Ordering::SeqCst);
        }
        fn voice_link_changed(&self, info: Option<VoiceLinkInfo>) {
            self.voice.lock().unwrap().push(info);
        }
    }

    pub(crate) fn acl(handle: u16, pb: u16, payload: &[u8]) -> Vec<u8> {
        let mut p = (handle | (pb << 12)).to_le_bytes().to_vec();
        p.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        p.extend_from_slice(payload);
        p
    }

    pub(crate) fn l2(cid: u16, data: &[u8]) -> Vec<u8> {
        let mut p = (data.len() as u16).to_le_bytes().to_vec();
        p.extend_from_slice(&cid.to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    pub(crate) fn sig(code: u8, id: u8, data: &[u8]) -> Vec<u8> {
        let mut p = vec![code, id];
        p.extend_from_slice(&(data.len() as u16).to_le_bytes());
        p.extend_from_slice(data);
        p
    }

    pub(crate) fn event(code: u8, params: &[u8]) -> Vec<u8> {
        let mut e = vec![code, params.len() as u8];
        e.extend_from_slice(params);
        e
    }

    pub(crate) struct Rig {
        pub(crate) proxy: Arc<HciProxy>,
        pub(crate) clock: Arc<FakeClock>,
        pub(crate) radio: Arc<Radio>,
        pub(crate) registry: Arc<Registry>,
        pub(crate) events: Arc<Events>,
        pub(crate) hd: Arc<AtomicBool>,
    }

    impl Rig {
        /// Reset done, 8 ACL buffers of 1021 bytes, no link.
        pub(crate) fn new() -> Self {
            let rig = Self::bare();
            rig.proxy.on_command(&[0x03, 0x0C, 0x00]);
            rig.feed_event(0x0E, &[0x01, 0x03, 0x0C, 0x00]);
            rig.feed_event(0x0E, &[0x01, 0x05, 0x10, 0x00, 0xFD, 0x03, 0x3C, 0x08, 0x00, 0x0A, 0x00]);
            rig.windows_events();
            rig
        }

        /// Attached to the radio, before any event.
        pub(crate) fn bare() -> Self {
            let clock = Arc::new(FakeClock(AtomicU64::new(10_000_000)));
            let proxy = HciProxy::with_clock(clock.clone());
            let radio = Arc::new(Radio::default());
            let registry = Arc::new(Registry { hands_free: Mutex::new(None), services: Mutex::new((false, 0)) });
            let events = Arc::new(Events::default());
            let hd = Arc::new(AtomicBool::new(false));
            proxy.set_sender(Some(radio.clone()));
            proxy.set_command_sender(Some(radio.clone()));
            proxy.add_listener(events.clone());
            proxy.set_registry(registry.clone());
            let h = hd.clone();
            proxy.set_hd_voice_on(Arc::new(move |_| h.load(Ordering::SeqCst)));
            Self { proxy, clock, radio, registry, events, hd }
        }

        /// Windows' Hands-Free off, AAP and a Hands-Free channel (3) in its cache.
        pub(crate) fn airpods_with_hands_free_off(&self) {
            *self.registry.services.lock().unwrap() = (true, 3);
            *self.registry.hands_free.lock().unwrap() = Some(false);
        }

        pub(crate) fn feed_event(&self, code: u8, params: &[u8]) {
            self.proxy.feed_events(&event(code, params), true);
        }

        pub(crate) fn connect(&self) {
            let mut p = vec![0x00];
            p.extend_from_slice(&HANDLE.to_le_bytes());
            p.extend_from_slice(&ADDR);
            p.extend_from_slice(&[0x01, 0x00]);
            self.feed_event(0x03, &p);
        }

        pub(crate) fn encrypt(&self) {
            let [h0, h1] = HANDLE.to_le_bytes();
            self.feed_event(0x08, &[0x00, h0, h1, 0x01]);
        }

        pub(crate) fn disconnect(&self, handle: u16) {
            let [h0, h1] = handle.to_le_bytes();
            self.feed_event(0x05, &[0x00, h0, h1, 0x13]);
        }

        pub(crate) fn signal_in(&self, code: u8, id: u8, data: &[u8]) {
            self.proxy.feed_acl(&acl(HANDLE, 0b10, &l2(0x0001, &sig(code, id, data))));
        }

        pub(crate) fn l2cap_in(&self, cid: u16, data: &[u8]) {
            self.proxy.feed_acl(&acl(HANDLE, 0b10, &l2(cid, data)));
        }

        /// Our PDUs sent since the last call: (handle, CID, payload), reassembled from their fragments.
        pub(crate) fn sent(&self) -> Vec<(u16, u16, Vec<u8>)> {
            let pdus = std::mem::take(&mut *self.radio.acl.lock().unwrap());
            pdus.into_iter()
                .map(|(handle, fragments)| {
                    let mut l2 = Vec::new();
                    for (i, f) in fragments.iter().enumerate() {
                        assert_eq!(u16_at(f, 0) & 0x0FFF, handle);
                        assert_eq!((u16_at(f, 0) >> 12) & 3, if i == 0 { 0 } else { 1 });
                        assert_eq!(usize::from(u16_at(f, 2)), f.len() - 4);
                        l2.extend_from_slice(&f[4..]);
                    }
                    assert_eq!(usize::from(u16_at(&l2, 0)), l2.len() - 4);
                    (handle, u16_at(&l2, 2), l2[4..].to_vec())
                })
                .collect()
        }

        /// Our signaling commands sent since the last call: (code, id, data).
        pub(crate) fn sent_signals(&self) -> Vec<(u8, u8, Vec<u8>)> {
            self.sent()
                .into_iter()
                .map(|(_, cid, p)| {
                    assert_eq!(cid, 0x0001, "not signaling: {p:02X?}");
                    assert_eq!(usize::from(u16_at(&p, 2)), p.len() - 4);
                    (p[0], p[1], p[4..].to_vec())
                })
                .collect()
        }

        pub(crate) fn commands(&self) -> Vec<Vec<u8>> {
            std::mem::take(&mut *self.radio.commands.lock().unwrap())
        }

        fn drain(&self, events: bool) -> Vec<Vec<u8>> {
            let mut out = Vec::new();
            loop {
                let mut buf = [0u8; 4096];
                let (n, _) = self.proxy.take(events, &mut buf);
                if n == 0 {
                    return out;
                }
                out.push(buf[..n].to_vec());
            }
        }

        /// Transfers Windows' ACL IN requests get.
        pub(crate) fn windows_acl(&self) -> Vec<Vec<u8>> {
            self.drain(false)
        }

        /// Transfers Windows' event requests get.
        pub(crate) fn windows_events(&self) -> Vec<Vec<u8>> {
            self.drain(true)
        }

        pub(crate) fn advance(&self, ms: u64) {
            self.clock.0.fetch_add(ms, Ordering::SeqCst);
            self.proxy.run_timers();
        }

        /// The app's AAP channel, opened on the encrypted link (AirPods' end REMOTE).
        pub(crate) fn open_aap(&self) -> Arc<AapChannel> {
            let ch = self.proxy.begin_open(ADDRESS).expect("open");
            let [l0, l1] = ch.local_cid.to_le_bytes();
            let s = self.sent_signals();
            assert_eq!(s.len(), 1);
            let connect_id = s[0].1;
            self.signal_in(0x03, connect_id, &[0x41, 0x00, l0, l1, 0, 0, 0, 0]);
            let config_id = self.sent_signals()[0].1;
            self.signal_in(0x04, 0x07, &[l0, l1, 0x00, 0x00, 0x01, 0x02, 0xA0, 0x02]);
            self.signal_in(0x05, config_id, &[l0, l1, 0x00, 0x00, 0x00, 0x00]);
            self.sent();
            assert_eq!(ch.open_result(), Some(0));
            ch
        }
    }

    /// A frame the AirPods (RFCOMM responder) send: commands with C/R 0, responses with C/R 1.
    pub(crate) fn rf(dlci: u8, control: u8, info: &[u8], credits: Option<u8>) -> Vec<u8> {
        let command = control == rfcomm::SABM || control == rfcomm::DISC || control == rfcomm::UIH;
        let address = (dlci << 2) | if command { 0x01 } else { 0x03 };
        let control = match credits {
            Some(_) => control | 0x10,
            None if control == rfcomm::UIH => control,
            None => control | 0x10,
        };
        let mut f = vec![address, control, ((info.len() << 1) | 1) as u8];
        if let Some(c) = credits {
            f.push(c);
        }
        f.extend_from_slice(info);
        let covered = if control & 0xEF == rfcomm::UIH { 2 } else { 3 };
        f.push(rfcomm::fcs(&f[..covered]));
        f
    }

    pub(crate) fn messages(ch: &AapChannel) -> Vec<Vec<u8>> {
        std::iter::from_fn(|| ch.try_message()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use wair_ipc::aap::FromService;

    const MIC_START: [u8; 12] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x03, 0x01];

    #[test]
    fn aap_channel_opens_with_l2cap_connect_and_configure() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.proxy.begin_open(ADDRESS).unwrap();
        assert_eq!(ch.local_cid, 0x7F40);
        // Connection Request for PSM 0x1001 from our first CID and signaling id, as one ACL packet.
        let pdus = std::mem::take(&mut *rig.radio.acl.lock().unwrap());
        assert_eq!(
            pdus,
            [(HANDLE, vec![vec![0x0B, 0x00, 0x0C, 0x00, 0x08, 0x00, 0x01, 0x00, 0x02, 0xC0, 0x04, 0x00, 0x01, 0x10, 0x40, 0x7F]])]
        );
        // Connection Response: DCID 0x0041 (theirs), SCID ours, success.
        rig.signal_in(0x03, 0xC0, &[0x41, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        // Our Configuration Request: their CID, no flags, MTU 1691.
        assert_eq!(rig.sent_signals(), [(0x04, 0xC1, vec![0x41, 0x00, 0x00, 0x00, 0x01, 0x02, 0x9B, 0x06])]);
        // Their Configuration Request (MTU 672): answered success, naming their CID.
        rig.signal_in(0x04, 0x07, &[0x40, 0x7F, 0x00, 0x00, 0x01, 0x02, 0xA0, 0x02]);
        assert_eq!(rig.sent_signals(), [(0x05, 0x07, vec![0x41, 0x00, 0x00, 0x00, 0x00, 0x00])]);
        assert_eq!(ch.open_result(), None);
        // Their Configuration Response to ours: the channel is open.
        rig.signal_in(0x05, 0xC1, &[0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(ch.open_result(), Some(0));
        assert!(ch.is_open());
        assert_eq!(ch.remote_cid(), 0x0041);
        assert_eq!(rig.proxy.wait_open(&ch, &|| false), 0);
        // Windows never saw any of it.
        assert!(rig.windows_acl().is_empty());
        assert!(messages(&ch).is_empty());
    }

    #[test]
    fn open_waits_for_encryption_and_reports_errors() {
        let rig = Rig::new();
        assert_eq!(rig.proxy.begin_open(ADDRESS).err(), Some(error::NOT_CONNECTED));
        rig.connect();
        let ch = rig.proxy.begin_open(ADDRESS).unwrap();
        assert!(rig.sent().is_empty(), "nothing before encryption");
        assert_eq!(rig.proxy.begin_open(ADDRESS).err(), Some(error::BUSY));
        rig.encrypt();
        assert_eq!(rig.sent_signals(), [(0x02, 0xC0, vec![0x01, 0x10, 0x40, 0x7F])]);
        // A second encryption change does not send it again.
        rig.encrypt();
        assert!(rig.sent().is_empty());
        // "No resources": refused.
        rig.signal_in(0x03, 0xC0, &[0x00, 0x00, 0x40, 0x7F, 0x04, 0x00, 0x00, 0x00]);
        assert_eq!(ch.open_result(), Some(error::REFUSED));
        assert!(ch.is_completed());
        // The link is free for another open.
        let again = rig.proxy.begin_open(ADDRESS).unwrap();
        assert_eq!(again.local_cid, 0x7F41);
        assert_eq!(rig.sent_signals(), [(0x02, 0xC1, vec![0x01, 0x10, 0x41, 0x7F])]);
        // A pending answer changes nothing; a Command Reject for our request refuses.
        rig.signal_in(0x03, 0xC1, &[0x00, 0x00, 0x41, 0x7F, 0x01, 0x00, 0x00, 0x00]);
        assert_eq!(again.open_result(), None);
        rig.signal_in(0x01, 0xC1, &[0x00, 0x00]);
        assert_eq!(again.open_result(), Some(error::REFUSED));
        assert!(rig.windows_acl().is_empty());
    }

    #[test]
    fn open_times_out_and_a_late_answer_is_closed() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let clock = rig.clock.clone();
        let result = rig.proxy.open(ADDRESS, &|| {
            clock.0.fetch_add(4000, Ordering::SeqCst);
            false
        });
        assert_eq!(result.err(), Some(error::TIMEOUT));
        assert_eq!(rig.sent_signals().len(), 1);
        // The AirPods accept after the app gave up: what they opened is closed at once.
        rig.signal_in(0x03, 0xC0, &[0x41, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(rig.sent_signals(), [(0x06, 0xC1, vec![0x41, 0x00, 0x40, 0x7F])]);
        // Their Disconnection Response is ours too.
        rig.signal_in(0x07, 0xC1, &[0x41, 0x00, 0x40, 0x7F]);
        assert!(rig.windows_acl().is_empty());
        // A client that went away ends the wait the same way.
        let ch = rig.proxy.begin_open(ADDRESS).unwrap();
        assert_eq!(rig.proxy.wait_open(&ch, &|| true), error::TIMEOUT);
    }

    #[test]
    fn configuration_refused_disconnects() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.proxy.begin_open(ADDRESS).unwrap();
        rig.sent();
        rig.signal_in(0x03, 0xC0, &[0x41, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        rig.sent();
        // "Unacceptable parameters".
        rig.signal_in(0x05, 0xC1, &[0x40, 0x7F, 0x00, 0x00, 0x01, 0x00]);
        assert_eq!(rig.sent_signals(), [(0x06, 0xC2, vec![0x41, 0x00, 0x40, 0x7F])]);
        assert_eq!(ch.open_result(), Some(error::REFUSED));
    }

    #[test]
    fn aap_data_both_ways() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.open_aap();
        let packet = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00];
        assert!(rig.proxy.send(&ch, &packet));
        assert_eq!(rig.sent(), [(HANDLE, REMOTE, packet.to_vec())]);
        // Inbound on our CID: to the app, framed as DATA; never to Windows.
        let inbound = [0x04, 0x00, 0x04, 0x00, 0x04, 0x00, 0x03, 0x02, 0x01, 0x64, 0x02];
        rig.l2cap_in(0x7F40, &inbound);
        let m = messages(&ch);
        assert_eq!(m.len(), 1);
        assert_eq!(FromService::decode(&m[0]).unwrap(), FromService::Data(&inbound));
        assert!(rig.windows_acl().is_empty());
        // Split over ACL fragments and over transfers.
        let long: Vec<u8> = (0..40).collect();
        let pdu = l2(0x7F40, &long);
        let mut stream = acl(HANDLE, 0b10, &pdu[..10]);
        stream.extend_from_slice(&acl(HANDLE, 0b01, &pdu[10..]));
        rig.proxy.feed_acl(&stream[..5]);
        rig.proxy.feed_acl(&stream[5..21]);
        rig.proxy.feed_acl(&stream[21..]);
        assert_eq!(messages(&ch), [[&[0u8][..], &long].concat()]);
        assert!(rig.windows_acl().is_empty());
    }

    #[test]
    fn our_pdus_are_fragmented_to_the_controller_buffer_size() {
        let rig = Rig::new();
        // 27-byte ACL buffers.
        rig.feed_event(0x0E, &[0x01, 0x05, 0x10, 0x00, 27, 0x00, 0x3C, 0x08, 0x00, 0x0A, 0x00]);
        rig.connect();
        rig.encrypt();
        let ch = rig.open_aap();
        let packet: Vec<u8> = (0..50).collect();
        rig.proxy.send(&ch, &packet);
        let pdus = std::mem::take(&mut *rig.radio.acl.lock().unwrap());
        let fragments = &pdus[0].1;
        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0][..8], [0x0B, 0x00, 27, 0x00, 50, 0x00, 0x41, 0x00]);
        assert_eq!(fragments[1][..4], [0x0B, 0x10, 27, 0x00]);
        assert_eq!(fragments[1].len(), 4 + 27);
    }

    #[test]
    fn windows_traffic_passes_byte_exact_one_packet_per_transfer() {
        let rig = Rig::new();
        rig.connect();
        let a = acl(HANDLE, 0b10, &l2(0x0040, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14]));
        let b = acl(HANDLE, 0b10, &l2(0x0042, &[0xAA; 3]));
        let mut both = a.clone();
        both.extend_from_slice(&b);
        rig.proxy.feed_acl(&both);
        assert_eq!(rig.windows_acl(), [a.clone(), b.clone()]);
        // A short request gets the packet in pieces; a cancelled one is put back.
        rig.proxy.feed_acl(&a);
        let mut buf = [0u8; 8];
        let (n, ended) = rig.proxy.take(false, &mut buf);
        assert_eq!((n, ended), (8, false));
        rig.proxy.put_back(false, buf.to_vec(), false);
        assert_eq!(rig.windows_acl(), [a]);
        // Signaling for Windows (a connection request for SDP) passes whole.
        let sdp = acl(HANDLE, 0b10, &l2(0x0001, &sig(0x02, 0x03, &[0x01, 0x00, 0x45, 0x00])));
        rig.proxy.feed_acl(&sdp);
        assert_eq!(rig.windows_acl(), [sdp]);
        // Unknown handle: passed through.
        let other = acl(0x0099, 0b10, &l2(0x0040, &[1]));
        rig.proxy.feed_acl(&other);
        assert_eq!(rig.windows_acl(), [other]);
    }

    #[test]
    fn signaling_frame_with_ours_and_windows_is_split() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.proxy.begin_open(ADDRESS).unwrap();
        rig.sent();
        // One signaling PDU: an echo request for Windows, then the answer to our request.
        let windows = sig(0x08, 0x02, &[0xAB]);
        let mut frame = windows.clone();
        frame.extend_from_slice(&sig(0x03, 0xC0, &[0x41, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]));
        rig.l2cap_in(0x0001, &frame);
        assert_eq!(rig.windows_acl(), [acl(HANDLE, 0b10, &l2(0x0001, &windows))]);
        assert_eq!(rig.sent_signals()[0].0, 0x04);
        assert_eq!(ch.remote_cid(), REMOTE);
    }

    #[test]
    fn closing_link_loss_and_remote_disconnect() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        // Closed by the app: Disconnection Request (DCID theirs, SCID ours); the app gets ENDED 0.
        let ch = rig.open_aap();
        rig.proxy.close(&ch);
        assert_eq!(rig.sent_signals(), [(0x06, 0xC2, vec![0x41, 0x00, 0x40, 0x7F])]);
        assert_eq!(messages(&ch), [vec![msg::ENDED, 0, 0, 0, 0]]);
        assert!(ch.is_completed());
        assert!(!rig.proxy.send(&ch, &[1, 2, 3, 4]));
        // Closed by the AirPods: answered, ENDED 0.
        let ch = rig.open_aap();
        let [l0, l1] = ch.local_cid.to_le_bytes();
        rig.signal_in(0x06, 0x0A, &[l0, l1, 0x41, 0x00]);
        assert_eq!(rig.sent_signals(), [(0x07, 0x0A, vec![l0, l1, 0x41, 0x00])]);
        assert_eq!(messages(&ch), [vec![msg::ENDED, 0, 0, 0, 0]]);
        // Link lost: ENDED 1167.
        let ch = rig.open_aap();
        rig.disconnect(HANDLE);
        let ended = messages(&ch);
        assert_eq!(FromService::decode(&ended[0]).unwrap(), FromService::Ended(error::NOT_CONNECTED));
        assert!(!rig.proxy.link_exists(HANDLE));
        // Closing it afterwards sends nothing.
        rig.proxy.close(&ch);
        assert!(rig.sent().is_empty());
        // Disconnection_Complete passes to Windows.
        assert!(rig.windows_events().concat().ends_with(&[0x05, 0x04, 0x00, 0x0B, 0x00, 0x13]));
    }

    #[test]
    fn advert_monitors_are_hidden_from_windows() {
        let rig = Rig::new();
        rig.proxy.on_command(&[0x30, 0xFD, 0x01, 0x00]);
        // Read_Supported_Features: all six features, event prefix EE FF.
        rig.feed_event(0x0E, &[0x01, 0x30, 0xFD, 0x00, 0x00, 0x3F, 0, 0, 0, 0, 0, 0, 0, 0x02, 0xEE, 0xFF]);
        let got = rig.windows_events().concat();
        assert!(got.ends_with(&[0x30, 0xFD, 0x00, 0x00, 0x13, 0, 0, 0, 0, 0, 0, 0, 0x02, 0xEE, 0xFF]), "{got:02X?}");
        // Other subcommands pass unchanged.
        rig.feed_event(0x0E, &[0x01, 0x30, 0xFD, 0x07, 0x03, 0x00]);
        assert!(rig.windows_events().concat().ends_with(&[0x30, 0xFD, 0x07, 0x03, 0x00]));
    }

    #[test]
    fn proximity_adverts_reach_the_engine_and_windows() {
        let rig = Rig::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        rig.proxy.set_on_advert(Arc::new(move |address, kind, rssi, data: &[u8]| s.lock().unwrap().push((address, kind, rssi, data.to_vec()))));
        let flags = [0x02, 0x01, 0x06];
        let case = [0x0A, 0xFF, 0x4C, 0x00, 0x07, 0x19, 0x01, 0x14, 0x20, 0x55, 0xAA];
        // Legacy report, two of them: an Apple advert of another type, then a case (random address).
        let mut legacy = vec![0x02, 0x02];
        legacy.extend([0x03, 0x00, 1, 2, 3, 4, 5, 6, 7]);
        legacy.extend([0x06, 0xFF, 0x4C, 0x00, 0x10, 0x02, 0x0B, 0xC0]);
        legacy.extend([0x00, 0x01, 0xB3, 0x8C, 0x66, 0x5C, 0xDA, 0x40, (flags.len() + case.len()) as u8]);
        legacy.extend(flags);
        legacy.extend(case);
        legacy.push(0xC3);
        rig.feed_event(0x3E, &legacy);
        // Extended report, complete, public address, RSSI -70 (0xBA).
        let mut extended = vec![0x0D, 0x01, 0x13, 0x00, 0x00, 1, 2, 3, 4, 5, 6, 0x01, 0x00, 0xFF, 0x7F, 0xBA, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        extended.push(case.len() as u8);
        extended.extend(case);
        rig.feed_event(0x3E, &extended);
        // Incomplete extended data and a truncated report are skipped.
        let mut incomplete = extended.clone();
        incomplete[2] = 0x33;
        rig.feed_event(0x3E, &incomplete);
        let truncated = &legacy[..legacy.len() - 3];
        rig.feed_event(0x3E, truncated);
        let data = vec![0x07, 0x19, 0x01, 0x14, 0x20, 0x55, 0xAA];
        assert_eq!(*seen.lock().unwrap(), [(0x40DA_5C66_8CB3, 1, -61, data.clone()), (0x0605_0403_0201, 0, -70, data)]);
        // Windows still gets every report, unchanged.
        let fed: Vec<u8> = [&legacy[..], &extended, &incomplete, truncated].iter().flat_map(|p| event(0x3E, p)).collect();
        assert_eq!(rig.windows_events().concat(), fed);
    }

    #[test]
    fn completed_packets_hide_ours_and_buffers_are_shared() {
        let rig = Rig::new();
        rig.connect();
        rig.windows_events();
        let windows = acl(HANDLE, 0b00, &l2(0x0040, &[1, 2, 3]));
        assert!(rig.proxy.reserve_out(&windows, &|| false));
        let ours = vec![acl(HANDLE, 0b00, &l2(0x7F40, &[9]))];
        assert!(rig.proxy.try_reserve_own(&ours));
        // At most one of ours outstanding.
        assert!(!rig.proxy.try_reserve_own(&ours));
        // Both completed: Windows hears of its own only.
        let [h0, h1] = HANDLE.to_le_bytes();
        rig.feed_event(0x13, &[0x01, h0, h1, 0x02, 0x00]);
        assert_eq!(rig.windows_events(), [vec![0x13, 0x05, 0x01, h0, h1, 0x01, 0x00]]);
        // Only ours completed: the event is consumed.
        assert!(rig.proxy.try_reserve_own(&ours));
        rig.feed_event(0x13, &[0x01, h0, h1, 0x01, 0x00]);
        assert!(rig.windows_events().is_empty());
        // Windows' transfer of 8 packets takes all buffers; a 9th waits (here: cancelled).
        let eight: Vec<u8> = (0..8).flat_map(|_| windows.clone()).collect();
        assert!(rig.proxy.reserve_out(&eight, &|| false));
        assert!(!rig.proxy.try_reserve_own(&ours), "no buffer left for ours");
        let calls = std::sync::atomic::AtomicUsize::new(0);
        assert!(!rig.proxy.reserve_out(&windows, &|| calls.fetch_add(1, Ordering::SeqCst) > 0));
        // The controller did not take the transfer: undone.
        rig.proxy.unreserve_out(&eight);
        assert!(rig.proxy.try_reserve_own(&ours));
    }

    #[test]
    fn link_loss_frees_its_buffers() {
        let rig = Rig::new();
        rig.connect();
        let eight: Vec<u8> = (0..8).flat_map(|_| acl(HANDLE, 0b00, &l2(0x0040, &[1]))).collect();
        assert!(rig.proxy.reserve_out(&eight, &|| false));
        rig.disconnect(HANDLE);
        rig.connect();
        assert!(rig.proxy.reserve_out(&eight, &|| false));
    }

    #[test]
    fn ours_wait_while_windows_is_inside_a_pdu() {
        let rig = Rig::new();
        rig.connect();
        let mut pdu = l2(0x0040, &[7; 100]);
        let rest = pdu.split_off(20);
        assert!(rig.proxy.reserve_out(&acl(HANDLE, 0b00, &pdu), &|| false));
        assert!(rig.proxy.must_defer(HANDLE));
        assert!(rig.proxy.reserve_out(&acl(HANDLE, 0b01, &rest[..50]), &|| false));
        assert!(rig.proxy.must_defer(HANDLE));
        assert!(rig.proxy.reserve_out(&acl(HANDLE, 0b01, &rest[50..]), &|| false));
        assert!(!rig.proxy.must_defer(HANDLE));
    }

    #[test]
    fn le_scans_listen_an_eighth_at_least() {
        let rig = Rig::new();
        // Extended, 1M PHY: passive, interval 0x0400, window 0x0012 -> 0x0080.
        let mut ext = vec![0x41, 0x20, 8, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x12, 0x00];
        rig.proxy.rewrite_command(&mut ext);
        assert_eq!(ext, [0x41, 0x20, 8, 0x00, 0x00, 0x01, 0x00, 0x00, 0x04, 0x80, 0x00]);
        // Two PHYs (1M and Coded): both widened; a wide window stays.
        let mut two = vec![0x41, 0x20, 13, 0x00, 0x00, 0x05, 0x00, 0x00, 0x04, 0x12, 0x00, 0x01, 0x60, 0x00, 0x30, 0x00];
        rig.proxy.rewrite_command(&mut two);
        assert_eq!(two[9..11], [0x80, 0x00]);
        assert_eq!(two[14..16], [0x30, 0x00]);
        // Legacy: type, interval 0x0800, window 0x0010 -> 0x0100.
        let mut legacy = vec![0x0B, 0x20, 7, 0x00, 0x00, 0x08, 0x10, 0x00, 0x00, 0x00];
        rig.proxy.rewrite_command(&mut legacy);
        assert_eq!(legacy[6..8], [0x00, 0x01]);
        // Truncated: left alone.
        let mut short = vec![0x41, 0x20, 3, 0x00, 0x00, 0x01];
        rig.proxy.rewrite_command(&mut short);
        assert_eq!(short, [0x41, 0x20, 3, 0x00, 0x00, 0x01]);
    }

    #[test]
    fn qos_setup_for_airpods_asks_a_short_poll_latency() {
        let rig = Rig::new();
        let mut qos = vec![0x07, 0x08, 20, 0x0B, 0x00, 0x00, 0x01];
        qos.extend_from_slice(&[0; 8]);
        qos.extend_from_slice(&25000u32.to_le_bytes());
        qos.extend_from_slice(&[0xFF; 4]);
        rig.connect();
        let mut other = qos.clone();
        rig.proxy.rewrite_command(&mut other);
        assert_eq!(other, qos, "not AirPods: unchanged");
        *rig.registry.services.lock().unwrap() = (true, 0);
        rig.disconnect(HANDLE);
        rig.connect();
        let mut airpods = qos.clone();
        rig.proxy.rewrite_command(&mut airpods);
        assert_eq!(airpods[15..19], 3750u32.to_le_bytes());
        assert_eq!(airpods[..15], qos[..15]);
        assert_eq!(airpods[19..], qos[19..]);
    }

    fn sco_setup(handle: u16) -> Vec<u8> {
        let mut c = vec![0x28, 0x04, 17];
        c.extend_from_slice(&handle.to_le_bytes());
        c.extend_from_slice(&[0; 15]);
        c
    }

    #[test]
    fn call_audio_setup_is_held_until_the_mic_settles() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.open_aap();
        assert!(rig.proxy.send(&ch, &MIC_START));
        rig.sent();
        rig.advance(100);
        // Windows sets up call audio: the app is told, the mic is stopped, the command held.
        assert!(rig.proxy.on_command(&sco_setup(HANDLE)));
        assert_eq!(rig.sent(), [(HANDLE, REMOTE, STOP_MICROPHONE.to_vec())]);
        assert_eq!(messages(&ch), [vec![msg::CALL_AUDIO, 1]]);
        assert!(rig.proxy.call_audio_held());
        rig.advance(499);
        assert!(rig.proxy.call_audio_held());
        rig.advance(1);
        assert!(!rig.proxy.call_audio_held());
        // A mic START while call audio is starting is dropped (but reported sent).
        assert!(rig.proxy.send(&ch, &MIC_START));
        assert!(rig.sent().is_empty());
        // Setup refused at once: call audio ended.
        rig.feed_event(0x0F, &[0x0D, 0x01, 0x28, 0x04]);
        assert_eq!(messages(&ch), [vec![msg::CALL_AUDIO, 0]]);
        // Without a recent mic change nothing is held.
        rig.advance(1000);
        assert!(!rig.proxy.on_command(&sco_setup(HANDLE)));
    }

    #[test]
    fn sco_links_track_call_audio() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.open_aap();
        // The device asks for call audio (Connection_Request, link type eSCO).
        let mut request = ADDR.to_vec();
        request.extend_from_slice(&[0x04, 0x02, 0x24, 0x02]);
        rig.feed_event(0x04, &request);
        assert_eq!(messages(&ch), [vec![msg::CALL_AUDIO, 1]]);
        // Windows accepts it; the link comes up.
        let mut sync = vec![0x00, 0x01, 0x01];
        sync.extend_from_slice(&ADDR);
        sync.extend_from_slice(&[0x02, 0x0C, 0x02, 0x3C, 0x00, 0x3C, 0x00, 0x03]);
        rig.feed_event(0x2C, &sync);
        assert!(rig.proxy.call_audio_active());
        assert_eq!(rig.events.started.load(Ordering::SeqCst), 1);
        assert!(rig.windows_events().concat().ends_with(&event(0x2C, &sync)));
        rig.disconnect(0x0101);
        assert!(!rig.proxy.call_audio_active());
        assert_eq!(rig.events.ended.load(Ordering::SeqCst), 1);
        assert_eq!(messages(&ch), [vec![msg::CALL_AUDIO, 0]]);
        // The ACL link is still there.
        assert!(rig.proxy.link_exists(HANDLE));
    }

    #[test]
    fn controller_trouble_and_version() {
        let rig = Rig::new();
        let version = |sub: u8| [0x01, 0x01, 0x10, 0x00, 0x0C, 0x00, 0x10, 0x0C, 0x0A, 0x00, sub, 0x22];
        rig.feed_event(0x0E, &version(0x11));
        assert_eq!(rig.proxy.manufacturer(), Some(0x000A));
        rig.feed_event(0x0E, &version(0x11));
        rig.feed_event(0x0E, &version(0x12));
        rig.feed_event(0x10, &[0x05]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while rig.events.trouble.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rig.events.trouble.lock().unwrap().len(), 2);
        // A new radio: the version is forgotten.
        rig.proxy.set_sender(None);
        assert_eq!(rig.proxy.manufacturer(), None);
    }

    #[test]
    fn events_are_parsed_across_transfers() {
        let rig = Rig::new();
        let e = event(0x0E, &[0x01, 0x09, 0x10, 0x00, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11]);
        rig.proxy.feed_events(&e[..1], false);
        rig.proxy.feed_events(&e[1..4], false);
        assert!(rig.windows_events().is_empty());
        rig.proxy.feed_events(&e[4..], true);
        assert_eq!(rig.windows_events(), std::slice::from_ref(&e));
        // A cut-off event is dropped; the next one is read from its start.
        rig.proxy.feed_events(&e[..5], true);
        rig.proxy.feed_events(&e, true);
        assert_eq!(rig.windows_events(), [e]);
    }

    #[test]
    fn bulk_in_before_reset_passes_raw_and_commands_are_timed() {
        let rig = Rig::bare();
        rig.proxy.on_command(&[0x03, 0x0C, 0x00]);
        rig.clock.0.fetch_add(30, Ordering::SeqCst);
        assert_eq!(rig.proxy.unanswered_ms(), 30);
        // Before the reset completes, bulk IN is not parsed as ACL.
        rig.proxy.feed_acl(&[0xFF, 0x05, 0x06]);
        assert_eq!(rig.windows_acl(), [vec![0xFF, 0x05, 0x06]]);
        rig.feed_event(0x0E, &[0x01, 0x03, 0x0C, 0x00]);
        assert_eq!(rig.proxy.unanswered_ms(), 0);
        // Now ACL is framed: an ACL packet arriving in two transfers goes to Windows as one.
        let p = acl(HANDLE, 0b10, &l2(0x0040, &[1, 2]));
        rig.proxy.feed_acl(&p[..3]);
        rig.proxy.feed_acl(&p[3..]);
        assert_eq!(rig.windows_acl(), [p]);
    }

    #[test]
    fn rfcomm_from_the_airpods_refused_while_hands_free_is_off() {
        let rig = Rig::new();
        *rig.registry.services.lock().unwrap() = (true, 0);
        *rig.registry.hands_free.lock().unwrap() = Some(false);
        rig.connect();
        rig.encrypt();
        // No cached channel: nothing declined from here.
        assert!(rig.sent().is_empty());
        rig.signal_in(0x02, 0x05, &[0x03, 0x00, 0x45, 0x00]);
        // "PSM not supported", their SCID echoed; Windows never sees the request.
        assert_eq!(rig.sent_signals(), [(0x03, 0x05, vec![0x00, 0x00, 0x45, 0x00, 0x02, 0x00, 0x00, 0x00])]);
        assert!(rig.windows_acl().is_empty());
        // Hands-Free on in Windows: its own business.
        *rig.registry.hands_free.lock().unwrap() = Some(true);
        rig.signal_in(0x02, 0x06, &[0x03, 0x00, 0x46, 0x00]);
        assert!(rig.sent().is_empty());
        assert_eq!(rig.windows_acl().len(), 1);
    }

    #[test]
    fn hands_free_decline_full_exchange() {
        let rig = Rig::new();
        rig.airpods_with_hands_free_off();
        rig.connect();
        assert!(rig.sent().is_empty(), "waits for encryption");
        rig.encrypt();
        // L2CAP to RFCOMM (PSM 3) from our first CID.
        assert_eq!(rig.sent_signals(), [(0x02, 0xC0, vec![0x03, 0x00, 0x40, 0x7F])]);
        rig.signal_in(0x03, 0xC0, &[0x50, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        // Configuration Request without options.
        assert_eq!(rig.sent_signals(), [(0x04, 0xC1, vec![0x50, 0x00, 0x00, 0x00])]);
        rig.signal_in(0x04, 0x09, &[0x40, 0x7F, 0x00, 0x00]);
        assert_eq!(rig.sent_signals(), [(0x05, 0x09, vec![0x50, 0x00, 0x00, 0x00, 0x00, 0x00])]);
        rig.signal_in(0x05, 0xC1, &[0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        // SABM on DLC 0.
        assert_eq!(rig.sent(), [(HANDLE, 0x0050, vec![0x03, 0x3F, 0x01, 0x1C])]);
        rig.l2cap_in(0x7F40, &rf(0, rfcomm::UA, &[], None));
        // PN for DLCI 6 (server channel 3): credit-based flow control, N1 127, 7 credits.
        assert_eq!(
            rig.sent(),
            [(HANDLE, 0x0050, vec![0x03, 0xEF, 0x15, 0x83, 0x11, 0x06, 0xF0, 0x07, 0x00, 0x7F, 0x00, 0x00, 0x07, 0x70])]
        );
        rig.l2cap_in(0x7F40, &rf(0, rfcomm::UIH, &[0x81, 0x11, 0x06, 0xE0, 0x07, 0x00, 0x7F, 0x00, 0x00, 0x05], None));
        let sabm = rfcomm::command(6, rfcomm::SABM);
        assert_eq!(sabm, [0x1B, 0x3F, 0x01, rfcomm::fcs(&[0x1B, 0x3F, 0x01])]);
        assert_eq!(rig.sent(), [(HANDLE, 0x0050, sabm)]);
        rig.l2cap_in(0x7F40, &rf(6, rfcomm::UA, &[], None));
        // Modem Status for the DLC.
        assert_eq!(rig.sent(), [(HANDLE, 0x0050, vec![0x03, 0xEF, 0x09, 0xE3, 0x05, 0x1B, 0x8D, 0x70])]);
        // Their first AT command: ERROR, then DISC on the DLC.
        rig.l2cap_in(0x7F40, &rf(6, rfcomm::UIH, b"AT+BRSF=959\r", Some(0x21)));
        let sent = rig.sent();
        assert_eq!(sent.len(), 2, "{sent:02X?}");
        assert_eq!(sent[0].2, rfcomm::data(6, b"\r\nERROR\r\n"));
        assert_eq!(sent[0].2[..3], [0x1B, 0xEF, 0x13]);
        assert_eq!(sent[1].2, rfcomm::command(6, rfcomm::DISC));
        rig.l2cap_in(0x7F40, &rf(6, rfcomm::UA, &[], None));
        assert_eq!(rig.sent(), [(HANDLE, 0x0050, vec![0x03, 0x53, 0x01, 0xFD])]);
        rig.l2cap_in(0x7F40, &rf(0, rfcomm::UA, &[], None));
        // L2CAP Disconnection Request (DCID theirs, SCID ours), answered.
        assert_eq!(rig.sent_signals(), [(0x06, 0xC2, vec![0x50, 0x00, 0x40, 0x7F])]);
        rig.signal_in(0x07, 0xC2, &[0x50, 0x00, 0x40, 0x7F]);
        assert!(rig.windows_acl().is_empty(), "all of it hidden from Windows");
        // The 5 s limit finds nothing left to cut.
        rig.advance(5000);
        assert!(rig.sent().is_empty());
    }

    #[test]
    fn hands_free_decline_is_cut_short_without_an_at_command() {
        let rig = Rig::new();
        rig.airpods_with_hands_free_off();
        rig.connect();
        rig.encrypt();
        rig.signal_in(0x03, 0xC0, &[0x50, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        rig.signal_in(0x04, 0x09, &[0x40, 0x7F, 0x00, 0x00]);
        rig.signal_in(0x05, 0xC1, &[0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        rig.l2cap_in(0x7F40, &rf(0, rfcomm::UA, &[], None));
        rig.l2cap_in(0x7F40, &rf(0, rfcomm::UIH, &[0x81, 0x11, 0x06, 0xE0, 0x07, 0x00, 0x7F, 0x00, 0x00, 0x05], None));
        rig.l2cap_in(0x7F40, &rf(6, rfcomm::UA, &[], None));
        rig.sent();
        rig.advance(999);
        assert!(rig.sent().is_empty());
        rig.advance(1);
        let sent = rig.sent();
        assert!(!sent.is_empty(), "the silent decline is closed after 1 s");
        assert!(rig.windows_acl().is_empty());
    }

    #[test]
    fn hands_free_decline_refused_ends() {
        let rig = Rig::new();
        rig.airpods_with_hands_free_off();
        rig.connect();
        rig.encrypt();
        rig.sent();
        // Refused (no resources): ended, nothing to close.
        rig.signal_in(0x03, 0xC0, &[0x00, 0x00, 0x40, 0x7F, 0x04, 0x00, 0x00, 0x00]);
        assert!(rig.sent().is_empty());
        rig.advance(5000);
        assert!(rig.sent().is_empty());
        assert!(rig.windows_acl().is_empty());
    }

    #[test]
    fn reset_ends_channels_and_drops_link_state() {
        let rig = Rig::new();
        rig.connect();
        rig.encrypt();
        let ch = rig.open_aap();
        rig.proxy.on_command(&[0x03, 0x0C, 0x00]);
        assert!(!rig.proxy.link_exists(HANDLE));
        assert_eq!(FromService::decode(&messages(&ch)[0]).unwrap(), FromService::Ended(error::NOT_CONNECTED));
    }

    #[test]
    fn byte_queue_packet_ends_and_put_back() {
        let mut q = ByteQueue::default();
        q.add(vec![1, 2, 3]);
        q.add(vec![]);
        q.add(vec![4]);
        q.end();
        q.add(vec![5, 6]);
        q.end();
        let mut buf = [0u8; 2];
        assert_eq!(q.take(&mut buf), (2, false));
        assert_eq!(buf, [1, 2]);
        // Cancelled: back in front, the rest of the chunk after it.
        q.put_back(vec![1, 2], false);
        let mut buf = [0u8; 16];
        assert_eq!(q.take(&mut buf), (4, true));
        assert_eq!(buf[..4], [1, 2, 3, 4]);
        assert_eq!(q.take(&mut buf), (2, true));
        assert_eq!(q.take(&mut buf), (0, false));
        // A put-back packet end stays.
        q.add(vec![7]);
        q.put_back(vec![6], true);
        assert_eq!(q.take(&mut buf), (1, true));
        assert_eq!(q.take(&mut buf), (1, false));
        assert_eq!(q.take(&mut buf), (0, false));
    }

    fn mic_audio(n: u8) -> Vec<u8> {
        vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00, n]
    }

    #[test]
    fn mic_audio_for_a_slow_app_is_capped() {
        let ch = AapChannel::new(HANDLE, 1, 0x7F40);
        for n in 0..6 {
            ch.deliver(&mic_audio(n));
        }
        // Control packets always pass.
        ch.deliver(&[0x04, 0x00, 0x04, 0x00, 0x09, 0x00]);
        let m = messages(&ch);
        assert_eq!(m.len(), 5);
        assert_eq!(m[3], [&[msg::DATA][..], &mic_audio(3)].concat());
        for x in &m {
            ch.sent(x);
        }
        ch.deliver(&mic_audio(9));
        assert_eq!(messages(&ch).len(), 1);
    }

    #[test]
    fn voice_state_and_msbc_downlink_framing() {
        let ch = AapChannel::new(HANDLE, 1, 0x7F40);
        // No link up: downlink ignored, zeros sent.
        ch.add_downlink(&[1; 60]);
        assert_eq!(ch.take_downlink(4), [0; 4]);
        // mSBC: the H2 sequence stamped per 60-byte packet.
        ch.send_voice_state(1, 2, 12, 60, 60);
        let m = messages(&ch);
        assert_eq!(
            FromService::decode(&m[0]).unwrap(),
            FromService::VoiceState(msg::VoiceLink { state: msg::VoiceLinkState::Up, codec: 2, interval: 12, packet_in: 60, packet_out: 60 })
        );
        ch.add_downlink(&[0x01; 120]);
        assert_eq!(ch.take_downlink(60)[..2], [0x01, 0x08]);
        assert_eq!(ch.take_downlink(60)[1], 0x38);
        // Runs dry: the silent unit, stamped too.
        ch.set_silence(&[0xAD; 60]);
        assert_eq!(ch.take_downlink(60)[..3], [0xAD, 0xC8, 0xAD]);
        // Over 8 packets queued: the oldest whole packets dropped (stamped F8 08, kept from 38 on).
        ch.add_downlink(&[0x02; 600]);
        assert_eq!(ch.take_downlink(60)[..2], [0x02, 0x38]);
        for _ in 0..7 {
            assert_eq!(ch.take_downlink(60)[0], 0x02);
        }
        assert_eq!(ch.take_downlink(60)[0], 0xAD);
        // Down: queue cleared, codec forgotten.
        ch.send_voice_state(0, 2, 0, 0, 0);
        ch.add_downlink(&[3; 60]);
        assert_eq!(ch.take_downlink(2), [0, 0]);
    }

    #[test]
    fn apple_codec_units_get_sequence_numbers_and_cvsd_stays() {
        let ch = AapChannel::new(HANDLE, 1, 0x7F40);
        ch.send_voice_state(1, 127, 6, 60, 60);
        // Three units: [sequence][length][data...]
        ch.add_downlink(&[0xEE, 2, 0xA, 0xB, 0xEE, 1, 0xC, 0xEE, 3, 1, 2, 3]);
        assert_eq!(ch.take_downlink(12), [0, 2, 0xA, 0xB, 1, 1, 0xC, 2, 3, 1, 2, 3]);
        ch.set_silence(&[0xEE, 1, 0]);
        assert_eq!(ch.take_downlink(4), [3, 1, 0, 4]);
        // CVSD: as it is.
        ch.send_voice_state(0, 127, 0, 0, 0);
        ch.send_voice_state(1, 1, 6, 48, 48);
        ch.add_downlink(&[7, 8, 9]);
        assert_eq!(ch.take_downlink(3), [7, 8, 9]);
    }

    #[test]
    fn voice_data_for_a_slow_app_is_capped() {
        let ch = AapChannel::new(HANDLE, 1, 0x7F40);
        for n in 0..20 {
            ch.send_voice_data(&[n]);
        }
        let m = messages(&ch);
        assert_eq!(m.len(), 16);
        assert_eq!(m[0], [msg::VOICE_DATA, 0]);
        ch.sent(&m[0]);
        ch.send_voice_data(&[99]);
        assert_eq!(messages(&ch), [vec![msg::VOICE_DATA, 99]]);
    }
}
