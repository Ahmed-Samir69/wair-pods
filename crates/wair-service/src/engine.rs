//! The engine (`Engine.cs`): binds the Bluetooth adapter to WinUSB, serves it and the wair-pods mic
//! to usbip-win2, and restarts when the radio is lost. Guard: 3 failed takeovers within 10 minutes
//! give the adapter back to its native driver until the app asks to retry.
//!
//! What the engine does to the system (the radio driver, usbip-win2's command line, its state
//! under `HKLM\SOFTWARE\WPods\Service`) goes through [`Platform`], so the restore and Guard logic
//! runs against a fake in the tests; the supervisor's state machine is [`supervise`] over
//! [`Supervised`]. [`ServiceHooks`] is what the command line (`setup.rs`) drives.

use std::collections::VecDeque;
use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use wair_ipc::status::ServiceState;

use crate::hci::proxy::{AapChannel, BluetoothRegistry, HciProxy, ProxyListener, SystemClock};
use crate::mic_device::{self, MicDevice};
use crate::pipes::{self, AapHost, AapPipeServer, MicHost, MicPipeServer, StatusHost, StatusPipeServer, StopToken, UpdateControl};
use crate::radio_driver::{self, DeviceWatch, STATE_KEY};
use crate::radio_link::{RadioLink, WinUsbRadio};
use crate::registry::{self, Key};
use crate::setup::{EngineHooks, ServiceEngine};
use crate::updater::{self, Updater};
use crate::usbip::{self, UsbIpServer};
use crate::winusb::{WinUsbDevice, hex};

const FAILURE_WINDOW: Duration = Duration::from_secs(10 * 60);
const HEALTHY_SESSION: Duration = Duration::from_secs(60);
/// After a wake: how long the adapter is watched for lost state, and how long a command may wait for its answer.
const RESUME_WATCH: Duration = Duration::from_secs(20);
const UNANSWERED_LIMIT_MS: u64 = 3000;
/// Bluetooth company ID of Realtek Semiconductor.
const REALTEK_MANUFACTURER: u16 = 0x005D;
/// Real adapter resets requested by the vendor driver, at most this many a day.
const MAX_ADAPTER_RESETS: usize = 3;
const ADAPTER_RESET_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);
const STOPPING: &str = "service stopping";
/// AirPods adverts waiting for the app; more are dropped (the radio never waits for the pipe).
const ADVERT_QUEUE: usize = 64;

// The engine's values under STATE_KEY.
const GUARD_TRIPPED: &str = "GuardTripped";
/// Set by uninstall before it stops the service: the stop then also forgets the virtual devices.
const UNINSTALLING: &str = "Uninstalling";
/// Set by Setup after installing usbip-win2, which needs a restart; cleared when the service starts.
const WAITS_FOR_RESTART: &str = "WaitsForRestart";
/// Set by "--stop" before Setup replaces the files, so an update keeps the adapter on WinUSB.
const KEEP_ADAPTER_ON_STOP: &str = "KeepAdapterOnStop";
const MIC_ADDRESS: &str = "MicAddress";
const MIC_NAME: &str = "MicName";
const MIC_HD: &str = "MicHd";
/// Subkeys: per pair, HD voice on (`{address:X12}` = 1), and the mic name Windows saw first (by serial).
const HD_VOICE_KEY: &str = "HdVoice";
const MIC_NAMES_KEY: &str = "MicNames";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

// Platform

/// The system as the engine changes it: the radio driver (`RadioDriver`), usbip-win2's command
/// line (`UsbIpServer`'s statics) and the engine's state below [`STATE_KEY`] (`sub` "" for the key
/// itself, else a subkey).
pub(crate) trait Platform: Send + Sync {
    fn read_dword(&self, sub: &str, name: &str) -> Option<u32>;
    fn read_qword(&self, sub: &str, name: &str) -> Option<u64>;
    fn read_string(&self, sub: &str, name: &str) -> Option<String>;
    fn write_dword(&self, sub: &str, name: &str, value: u32) -> io::Result<()>;
    fn write_qword(&self, sub: &str, name: &str, value: u64) -> io::Result<()>;
    fn write_string(&self, sub: &str, name: &str, value: &str) -> io::Result<()>;
    fn delete_value(&self, sub: &str, name: &str) -> io::Result<()>;

    fn find(&self) -> Result<String, &'static str>;
    fn stored_instance(&self) -> Option<String>;
    fn set_stored_instance(&self, id: &str) -> io::Result<()>;
    fn bound_instances(&self) -> Vec<String>;
    fn remember_bound(&self, id: &str) -> io::Result<()>;
    fn bound_to_win_usb(&self, id: &str) -> bool;
    fn is_present(&self, id: &str) -> bool;
    fn is_disabled(&self, id: &str) -> bool;
    fn is_on_win_usb(&self, id: &str) -> bool;
    fn needs_restart(&self, id: &str) -> bool;
    /// Whether Windows asked for a restart.
    fn bind_win_usb(&self, id: &str) -> io::Result<bool>;
    /// Whether Windows asked for a restart.
    fn restore_native(&self, id: &str) -> io::Result<bool>;
    fn cycle_port(&self, id: &str) -> bool;
    fn mark_for_reinstall(&self, id: &str) -> bool;
    fn other_instances(&self, id: &str) -> Vec<String>;
    fn forget_hidden_subtree(&self, id: &str, include_root: bool, audio_only: bool) -> usize;
    fn carry_le_device_ids(&self) -> io::Result<usize>;
    /// `MicDevice.ForgetAllDevnodes`.
    fn forget_all_mic_devnodes(&self);

    fn usbip_installed(&self) -> bool;
    fn set_usbip_shutdown_task(&self, on: bool) -> io::Result<()>;
    /// Unplugs the virtual device on usbip-win2's `port`.
    fn detach(&self, port: i32);
    fn sleep(&self, d: Duration);
}

/// The real system.
pub(crate) struct SystemPlatform;

fn state_key(sub: &str) -> String { if sub.is_empty() { STATE_KEY.to_owned() } else { format!(r"{STATE_KEY}\{sub}") } }

fn open_state(sub: &str) -> Option<Key> { Key::open(&state_key(sub)).ok().flatten() }

impl Platform for SystemPlatform {
    fn read_dword(&self, sub: &str, name: &str) -> Option<u32> { open_state(sub)?.dword(name) }

    fn read_qword(&self, sub: &str, name: &str) -> Option<u64> { open_state(sub)?.qword(name) }

    fn read_string(&self, sub: &str, name: &str) -> Option<String> { open_state(sub)?.string(name) }

    fn write_dword(&self, sub: &str, name: &str, value: u32) -> io::Result<()> { Key::create(&state_key(sub))?.set_dword(name, value) }

    fn write_qword(&self, sub: &str, name: &str, value: u64) -> io::Result<()> { Key::create(&state_key(sub))?.set_qword(name, value) }

    fn write_string(&self, sub: &str, name: &str, value: &str) -> io::Result<()> { Key::create(&state_key(sub))?.set_string(name, value) }

    fn delete_value(&self, sub: &str, name: &str) -> io::Result<()> { Key::create(&state_key(sub))?.delete_value(name) }

    fn find(&self) -> Result<String, &'static str> { radio_driver::find() }

    fn stored_instance(&self) -> Option<String> { radio_driver::stored_instance() }

    fn set_stored_instance(&self, id: &str) -> io::Result<()> { radio_driver::set_stored_instance(Some(id)) }

    fn bound_instances(&self) -> Vec<String> { radio_driver::bound_instances() }

    fn remember_bound(&self, id: &str) -> io::Result<()> { radio_driver::remember_bound(id) }

    fn bound_to_win_usb(&self, id: &str) -> bool { radio_driver::bound_to_win_usb(id) }

    fn is_present(&self, id: &str) -> bool { radio_driver::is_present(id) }

    fn is_disabled(&self, id: &str) -> bool { radio_driver::is_disabled(id) }

    fn is_on_win_usb(&self, id: &str) -> bool { radio_driver::is_on_win_usb(id) }

    fn needs_restart(&self, id: &str) -> bool { radio_driver::needs_restart(id) }

    fn bind_win_usb(&self, id: &str) -> io::Result<bool> { radio_driver::bind_win_usb(id) }

    fn restore_native(&self, id: &str) -> io::Result<bool> { radio_driver::restore_native(id) }

    fn cycle_port(&self, id: &str) -> bool { radio_driver::cycle_port(id) }

    fn mark_for_reinstall(&self, id: &str) -> bool { radio_driver::mark_for_reinstall(id) }

    fn other_instances(&self, id: &str) -> Vec<String> { radio_driver::other_instances(id) }

    fn forget_hidden_subtree(&self, id: &str, include_root: bool, audio_only: bool) -> usize {
        radio_driver::forget_hidden_subtree(id, include_root, audio_only)
    }

    fn carry_le_device_ids(&self) -> io::Result<usize> { radio_driver::carry_le_device_ids() }

    fn forget_all_mic_devnodes(&self) { mic_device::forget_all_devnodes() }

    fn usbip_installed(&self) -> bool { UsbIpServer::client_installed() }

    fn set_usbip_shutdown_task(&self, on: bool) -> io::Result<()> { UsbIpServer::set_shutdown_task(on) }

    fn detach(&self, port: i32) {
        if let Err(e) = UsbIpServer::detach(port) {
            log::warn!(target: "usbip", "detach port {port}: {e}");
        }
    }

    fn sleep(&self, d: Duration) { thread::sleep(d) }
}

/// Windows' Bluetooth registry (`BluetoothRegistry.cs`) for the HCI proxy.
struct WindowsBluetooth;

impl BluetoothRegistry for WindowsBluetooth {
    fn hands_free_enabled(&self, radio: u64, device: u64) -> Option<bool> { registry::hands_free_enabled(radio, device) }

    fn read_services(&self, device: u64) -> (bool, u8) { registry::read_services(device) }
}

// The engine's state values

fn flag(p: &impl Platform, name: &str) -> bool { p.read_dword("", name) == Some(1) }

fn set_flag(p: &impl Platform, name: &str, on: bool) {
    if let Err(e) = p.write_dword("", name, u32::from(on)) {
        log::warn!(target: "engine", "{name} not stored: {e}");
    }
}

/// HD voice (experimental) is on for the pair: the service runs Hands-Free with it itself.
pub(crate) fn hd_voice_on(p: &impl Platform, address: u64) -> bool { p.read_dword(HD_VOICE_KEY, &format!("{address:012X}")) == Some(1) }

/// The pair the mic is for. `hd`: the mic carries HD voice (a model without the stereo mic), named
/// "HD" instead of "A2DP".
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MicWanted {
    pub(crate) address: u64,
    pub(crate) name: String,
    pub(crate) hd: bool,
}

fn stored_mic(p: &impl Platform) -> Option<MicWanted> {
    let address = p.read_qword("", MIC_ADDRESS)?;
    let name = p.read_string("", MIC_NAME)?;
    Some(MicWanted { address, name, hd: p.read_dword("", MIC_HD) == Some(1) })
}

fn known_mic_name(p: &impl Platform, address: u64) -> Option<String> { p.read_string(MIC_NAMES_KEY, &mic_device::serial_of(address)) }

/// A serial number from the real adapter's instance ID: stable for this adapter in this USB port.
pub(crate) fn radio_serial(id: &str) -> String {
    let hash = updater::sha256(id.to_uppercase().as_bytes()).unwrap_or_default();
    format!("WPODS{}", hex(&hash[..8]))
}

/// A fresh bus id per attach: usbip-win2 keeps retrying a broken import for a while, which must
/// never match a new one.
fn bus_id(n: u32) -> String { format!("1-{n}") }

/// Capped per day: a driver that keeps resetting the adapter has a problem a reset does not cure.
/// Records the reset when it may go ahead.
fn allow_adapter_reset(resets: &mut VecDeque<Instant>, now: Instant) -> bool {
    while resets.front().is_some_and(|&t| now.duration_since(t) > ADAPTER_RESET_WINDOW) {
        resets.pop_front();
    }
    if resets.len() >= MAX_ADAPTER_RESETS {
        return false;
    }
    resets.push_back(now);
    true
}

// Giving adapters back

/// Gives every adapter wair-pods bound back to its native driver. True when all are restored, or
/// on uninstall unplugged and marked to get it when plugged in again.
pub(crate) fn restore_native(p: &impl Platform) -> bool {
    let stored = p.stored_instance();
    let restored = restore_others(p, stored.as_deref());
    let Some(id) = stored else { return restored };
    if !p.is_present(&id) {
        return give_back_unplugged(p, &id) && restored;
    }
    if flag(p, UNINSTALLING) {
        let mut forgotten = 0;
        for other in p.other_instances(&id) {
            // The detach is not instant: wait until Windows has unplugged the virtual adapter.
            for _ in 0..50 {
                if !p.is_present(&other) {
                    break;
                }
                p.sleep(Duration::from_millis(100));
            }
            // Audio nodes only, so native audio devices get their plain names back; removing the
            // adapter, input or LE nodes can remove pairings the native adapter shares.
            forgotten += p.forget_hidden_subtree(&other, false, true);
        }
        p.forget_all_mic_devnodes();
        log::info!(target: "radio", "forgot {forgotten} hidden audio device nodes of the virtual adapter");
    }
    if !p.is_on_win_usb(&id) {
        return restored;
    }
    match p.carry_le_device_ids() {
        Ok(carried) if carried > 0 => log::info!(target: "radio", "stored the Device ID of {carried} LE devices paired on the virtual adapter"),
        Ok(_) => {}
        Err(e) => log::warn!(target: "radio", "Device IDs of LE devices not stored: {e}"),
    }
    // A re-plug starts the native driver when Windows asks for a restart (the adapter is still
    // held), and on uninstall makes Windows set the adapter's devices up fresh from the pairing data.
    match p.restore_native(&id) {
        Ok(restart) => {
            if restart || flag(p, UNINSTALLING) {
                p.cycle_port(&id);
            }
            restored
        }
        Err(e) => {
            log::error!(target: "radio", "restoring the native driver failed: {e}");
            false
        }
    }
}

/// Restores every bound adapter except `keep` still on WinUSB; false if one is not.
fn restore_others(p: &impl Platform, keep: Option<&str>) -> bool {
    let mut restored = true;
    for bound in p.bound_instances() {
        if keep.is_some_and(|k| bound.eq_ignore_ascii_case(k)) || !p.bound_to_win_usb(&bound) {
            continue;
        }
        if !p.is_present(&bound) {
            restored &= give_back_unplugged(p, &bound);
            continue;
        }
        match p.restore_native(&bound) {
            Ok(true) => {
                p.cycle_port(&bound);
            }
            Ok(false) => {}
            Err(e) => {
                log::error!(target: "radio", "restoring the native driver on {bound} failed: {e}");
                restored = false;
            }
        }
    }
    restored
}

/// An unplugged adapter's driver cannot be changed. On uninstall Windows is told to reinstall the
/// native driver on re-plug; otherwise `restore_unused` gives it back once it is plugged in.
fn give_back_unplugged(p: &impl Platform, id: &str) -> bool {
    if !p.bound_to_win_usb(id) {
        return true;
    }
    if !flag(p, UNINSTALLING) {
        return false;
    }
    if p.mark_for_reinstall(id) {
        log::info!(target: "radio", "{id} is unplugged: Windows installs its native driver again when it is plugged in");
        return true;
    }
    log::warn!(target: "radio", "{id} is unplugged and still on WinUSB, and could not be marked for its native driver");
    false
}

/// Gives unused adapters on WinUSB (all of them while the Guard tripped or usbip-win2 is missing)
/// their native driver back. Skipped while the stored adapter is unplugged, as `find` then picks
/// the next adapter.
pub(crate) fn restore_unused(p: &impl Platform) {
    let keep = if flag(p, GUARD_TRIPPED) || !p.usbip_installed() { None } else { p.stored_instance() };
    if keep.as_deref().is_some_and(|k| !p.is_present(k)) {
        return;
    }
    // A session records the stored adapter as bound too.
    restore_others(p, keep.as_deref());
}

/// Up to 15 s for the re-plugged adapter to come back on WinUSB.
fn wait_replugged(p: &impl Platform, id: &str, stopping: &dyn Fn() -> bool) {
    for _ in 0..60 {
        if stopping() || (p.is_present(id) && p.is_on_win_usb(id) && !p.needs_restart(id)) {
            return;
        }
        p.sleep(Duration::from_millis(250));
    }
}

/// Puts the adapter on WinUSB. Windows cannot restart an adapter onto WinUSB while it is open
/// (e.g. audio playing): it is re-plugged in software once, else `wait_free` runs (retry every
/// 5 s). Waiting never trips the Guard, and a stop ends it before any further driver switch:
/// `Some(STOPPING)` then.
fn prepare_adapter(p: &impl Platform, id: &str, stopping: &dyn Fn() -> bool, wait_free: &dyn Fn()) -> io::Result<Option<&'static str>> {
    let mut replugged = false;
    while !p.is_on_win_usb(id) || p.needs_restart(id) {
        if stopping() {
            return Ok(Some(STOPPING));
        }
        if !p.bind_win_usb(id)? && !p.needs_restart(id) {
            break;
        }
        if !replugged && !stopping() && p.cycle_port(id) {
            replugged = true;
            wait_replugged(p, id, stopping);
            continue;
        }
        wait_free();
        if stopping() {
            return Ok(Some(STOPPING));
        }
    }
    Ok(None)
}

// The supervisor

/// The service state and its detail; the app is reopened once, at the first outcome.
#[derive(Debug)]
pub(crate) struct StateCell {
    state: ServiceState,
    detail: String,
    relaunched: bool,
}

impl Default for StateCell {
    fn default() -> Self { Self { state: ServiceState::Starting, detail: String::new(), relaunched: false } }
}

impl StateCell {
    /// `None` when unchanged; else whether the app is to be reopened now (it closed for an
    /// update, and the outcome is known so it can show it).
    fn set(&mut self, state: ServiceState, detail: &str) -> Option<bool> {
        if self.state == state && self.detail == detail {
            return None;
        }
        self.state = state;
        detail.clone_into(&mut self.detail);
        let relaunch = !matches!(state, ServiceState::Starting | ServiceState::Updating) && !self.relaunched;
        self.relaunched |= relaunch;
        Some(relaunch)
    }
}

/// What the supervisor drives (`Engine` in the service).
pub(crate) trait Supervised {
    fn stopping(&self) -> bool;
    fn guard_tripped(&self) -> bool;
    /// The app asked to retry: the Guard is cleared (under the bind lock).
    fn clear_guard(&self);
    fn trip_guard(&self);
    fn usbip_installed(&self) -> bool;
    fn find(&self) -> Result<String, &'static str>;
    fn is_disabled(&self, id: &str) -> bool;
    fn set_state(&self, state: ServiceState, detail: &str);
    /// True when a retry was requested, false on timeout or stop; `None` waits for one of them.
    fn wait_retry(&self, timeout: Option<Duration>) -> bool;
    fn restore_unused(&self);
    fn restore_native(&self) -> bool;
    fn clear_running(&self);
    fn disable_usbip_shutdown_task(&self) -> io::Result<()>;
    /// One takeover until the radio or its USB/IP connection goes away: why it ended.
    fn run_session(&self, id: &str) -> io::Result<String>;
    /// The session ended for a re-plug after a wake (cleared).
    fn take_resume_restart(&self) -> bool;
    fn now(&self) -> Instant;
}

/// The supervisor thread: takes the adapter over again and again until the service stops, and
/// trips the Guard after 3 failed takeovers within 10 minutes.
pub(crate) fn supervise(s: &impl Supervised) {
    let mut failures: VecDeque<Instant> = VecDeque::new();
    while !s.stopping() {
        if s.guard_tripped() {
            s.set_state(ServiceState::Native, "");
            if !s.wait_retry(None) {
                continue;
            }
            s.clear_guard();
            failures.clear();
        }
        if !s.usbip_installed() {
            // Without usbip-win2 the adapter cannot work through wair-pods: give it back to Windows.
            s.set_state(ServiceState::Unsupported, "usbip-missing");
            s.restore_unused();
            s.wait_retry(Some(Duration::from_secs(30)));
            continue;
        }
        let id = match s.find() {
            Ok(id) => id,
            Err(reason) => {
                s.set_state(ServiceState::Unsupported, reason);
                s.wait_retry(Some(Duration::from_secs(10)));
                continue;
            }
        };
        if s.is_disabled(&id) {
            // Never re-enable an adapter turned off in Device Manager.
            s.set_state(ServiceState::Starting, "the Bluetooth adapter is disabled in Device Manager");
            s.wait_retry(Some(Duration::from_secs(10)));
            continue;
        }
        s.set_state(ServiceState::Starting, "");
        let started = s.now();
        // Before every attach: installing usbip-win2 again, also while the service runs, turns the task back on.
        let failed = match s.disable_usbip_shutdown_task().and_then(|()| s.run_session(&id)) {
            Ok(ended) => {
                log::info!(target: "engine", "session ended: {ended}");
                // A re-plug after resume is no failure, however short the session was.
                let short = s.now().duration_since(started) < HEALTHY_SESSION;
                let resumed = s.take_resume_restart();
                short && !resumed
            }
            Err(e) => {
                log::error!(target: "engine", "takeover failed: {e}");
                true
            }
        };
        if s.stopping() {
            break;
        }
        if failed {
            let now = s.now();
            failures.push_back(now);
            while failures.front().is_some_and(|&t| now.duration_since(t) > FAILURE_WINDOW) {
                failures.pop_front();
            }
            if failures.len() >= 3 {
                log::warn!(target: "engine", "3 failed takeovers within 10 minutes: giving the adapter back to Windows");
                s.clear_running();
                s.restore_native();
                s.trip_guard();
                continue;
            }
        }
        s.set_state(ServiceState::Starting, "");
        s.wait_retry(Some(Duration::from_secs(2)));
    }
}

// The command line's hooks

/// The engine as the command line uses it (`Engine`'s statics, `RadioDriver`, `UsbIpServer`).
pub(crate) struct ServiceHooks<P>(pub(crate) P);

/// The service's hooks: the real system.
pub(crate) static HOOKS: ServiceHooks<SystemPlatform> = ServiceHooks(SystemPlatform);

impl<P: Platform> EngineHooks for ServiceHooks<P> {
    fn restore_native(&self) -> bool { restore_native(&self.0) }

    fn guard_tripped(&self) -> bool { flag(&self.0, GUARD_TRIPPED) }

    fn set_guard_tripped(&self, on: bool) { set_flag(&self.0, GUARD_TRIPPED, on) }

    fn set_uninstalling(&self, on: bool) { set_flag(&self.0, UNINSTALLING, on) }

    fn set_waits_for_restart(&self, on: bool) { set_flag(&self.0, WAITS_FOR_RESTART, on) }

    fn keep_adapter_on_stop(&self) -> bool { flag(&self.0, KEEP_ADAPTER_ON_STOP) }

    fn set_keep_adapter_on_stop(&self, on: bool) { set_flag(&self.0, KEEP_ADAPTER_ON_STOP, on) }

    fn set_usbip_shutdown_task(&self, on: bool) {
        if let Err(e) = self.0.set_usbip_shutdown_task(on) {
            log::warn!(target: "usbip", "shutdown task not changed: {e}");
        }
    }

    fn replug(&self) -> bool { self.0.find().is_ok_and(|radio| self.0.cycle_port(&radio)) }

    fn stored_instance(&self) -> Option<String> { self.0.stored_instance() }

    fn is_present(&self, instance: &str) -> bool { self.0.is_present(instance) }

    fn is_on_winusb(&self, instance: &str) -> bool { self.0.is_on_win_usb(instance) }

    fn create(&self) -> Box<dyn ServiceEngine> { Box::new(Engine::new()) }
}

// The AAP pipe's host: the HCI proxy

/// One AAP channel as the AAP pipe holds it.
pub struct AapLink(Arc<AapChannel>);

impl pipes::AapChannel for AapLink {
    fn next_message(&self) -> Option<Vec<u8>> { self.0.next_message() }

    fn sent(&self, message: &[u8]) { self.0.sent(message) }
}

impl AapHost for HciProxy {
    type Channel = AapLink;

    fn open(&self, address: u64, gone: &StopToken) -> (u32, Option<Arc<AapLink>>) {
        match HciProxy::open(self, address, &|| gone.is_cancelled()) {
            Ok(ch) => (0, Some(Arc::new(AapLink(ch)))),
            Err(e) => (e, None),
        }
    }

    fn send(&self, channel: &AapLink, packet: &[u8]) -> bool { HciProxy::send(self, &channel.0, packet) }

    fn on_voice_message(&self, channel: &AapLink, message: &[u8]) { HciProxy::on_voice_message(self, &channel.0, message) }

    fn close(&self, channel: &AapLink) { HciProxy::close(self, &channel.0) }
}

// The engine

/// A thread whose end can be waited for with a timeout (C#'s `Thread.Join(ms)`).
struct Joinable(Receiver<()>);

impl Joinable {
    fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Option<Joinable> {
        let (done, finished) = mpsc::channel::<()>();
        let spawned = thread::Builder::new().name(name.into()).spawn(move || {
            let _done = done;
            f();
        });
        match spawned {
            Ok(_) => Some(Joinable(finished)),
            Err(e) => {
                log::error!(target: "engine", "{name} thread not started: {e}");
                None
            }
        }
    }

    fn join(&self, timeout: Duration) { let _ = self.0.recv_timeout(timeout); }
}

/// A manual-reset event.
#[derive(Default)]
struct Event {
    set: Mutex<bool>,
    changed: Condvar,
}

impl Event {
    fn set(&self) {
        *lock(&self.set) = true;
        self.changed.notify_all();
    }

    fn wait(&self, timeout: Duration) {
        let guard = lock(&self.set);
        let _ = self.changed.wait_timeout_while(guard, timeout, |set| !*set);
    }
}

/// The events the engine's threads wait on.
#[derive(Default)]
struct Signals {
    stop: bool,
    retry: bool,
    /// Auto-reset: consumed by the wait that sees it.
    mic_changed: bool,
    running: bool,
}

/// Under the engine's lock: the state, the wanted mic and the attached mic's connection.
#[derive(Default)]
struct Guarded {
    state: StateCell,
    mic_wanted: Option<MicWanted>,
    /// The attached mic's connection (an id and a handle to close it) and usbip-win2 port.
    mic_client: Option<(u64, TcpStream)>,
    mic_port: i32,
}

/// Records controller trouble while the adapter is watched after a wake.
#[derive(Default)]
struct Trouble(Mutex<Option<String>>);

impl ProxyListener for Trouble {
    fn controller_trouble(&self, reason: &str) { *lock(&self.0) = Some(reason.to_owned()); }
}

/// What a removal of the adapter by Windows needs while a session runs.
#[derive(Default)]
struct Gate {
    link: Option<Arc<RadioLink>>,
    removing: bool,
}

struct Inner {
    platform: SystemPlatform,
    hci: Arc<HciProxy>,
    stop: StopToken,
    /// Set with `stop`: the USB/IP attaches' cancel flag.
    stopping: AtomicBool,
    signals: Mutex<Signals>,
    signaled: Condvar,
    guarded: Mutex<Guarded>,
    /// Serializes the driver switches of a takeover and of `restore_unused`.
    bind_lock: Mutex<()>,
    /// Run once when the service stops (the session's clean detach; C#'s `_stop.Token.Register`).
    on_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    status: OnceLock<Arc<StatusPipeServer<Inner>>>,
    mic_pipe: OnceLock<Arc<MicPipeServer<Inner>>>,
    aap_pipe: AapPipeServer<HciProxy>,
    server: Mutex<Option<Arc<UsbIpServer>>>,
    supervisor: Mutex<Option<Joinable>>,
    mic_thread: Mutex<Option<Joinable>>,
    mic: Mutex<Option<Arc<MicDevice>>>,
    mic_clients: AtomicU64,
    bus_ids: AtomicU32,
    suspended: AtomicBool,
    resume_restart: AtomicBool,
    link: Mutex<Option<Arc<RadioLink>>>,
    removed_watch: Mutex<Option<DeviceWatch>>,
    adapter_resets: Mutex<VecDeque<Instant>>,
    /// `None` while an update is being installed at start.
    updater: Mutex<Option<Arc<Updater>>>,
}

/// The engine behind the service (`Engine`).
pub(crate) struct Engine(Arc<Inner>);

impl Engine {
    pub(crate) fn new() -> Engine {
        let hci = HciProxy::new();
        hci.set_hd_voice_on(Arc::new(|address| hd_voice_on(&SystemPlatform, address)));
        hci.set_registry(Arc::new(WindowsBluetooth));
        let guarded = Guarded { mic_wanted: stored_mic(&SystemPlatform), ..Guarded::default() };
        let inner = Arc::new(Inner {
            platform: SystemPlatform,
            aap_pipe: AapPipeServer::new(hci.clone()),
            hci,
            stop: StopToken::new(),
            stopping: AtomicBool::new(false),
            signals: Mutex::default(),
            signaled: Condvar::new(),
            guarded: Mutex::new(guarded),
            bind_lock: Mutex::new(()),
            on_stop: Mutex::new(None),
            status: OnceLock::new(),
            mic_pipe: OnceLock::new(),
            server: Mutex::new(None),
            supervisor: Mutex::new(None),
            mic_thread: Mutex::new(None),
            mic: Mutex::new(None),
            mic_clients: AtomicU64::new(0),
            bus_ids: AtomicU32::new(0),
            suspended: AtomicBool::new(false),
            resume_restart: AtomicBool::new(false),
            link: Mutex::new(None),
            removed_watch: Mutex::new(None),
            adapter_resets: Mutex::default(),
            updater: Mutex::new(None),
        });
        let _ = inner.status.set(StatusPipeServer::new(inner.clone()));
        let _ = inner.mic_pipe.set(MicPipeServer::new(inner.clone()));
        Engine(inner)
    }
}

impl ServiceEngine for Engine {
    fn start(&self) {
        let i = &self.0;
        set_flag(&i.platform, KEEP_ADAPTER_ON_STOP, false);
        set_flag(&i.platform, WAITS_FOR_RESTART, false);
        updater::protect_data_folder();
        if let Some(status) = i.status.get()
            && let Err(e) = status.run(&i.stop)
        {
            log::warn!(target: "pipe", "status pipe not served: {e}");
        }
        // A downloaded update installs before any takeover; if Setup fails, the service starts as usual.
        let starter = i.clone();
        if updater::install_staged_at_start(move || {
            if !starter.stopping() {
                starter.start_running();
            }
        }) {
            i.set_state(ServiceState::Updating, "installing an update");
            return;
        }
        i.start_running();
    }

    fn stop(&self, restore_native: bool) {
        let i = &self.0;
        drop(lock(&i.removed_watch).take());
        i.stop.cancel();
        i.stopping.store(true, Ordering::SeqCst);
        i.signal(|s| s.stop = true);
        let on_stop = lock(&i.on_stop).take();
        if let Some(f) = on_stop {
            f();
        }
        i.detach_mic();
        i.signal(|s| s.mic_changed = true);
        if let Some(t) = lock(&i.supervisor).take() {
            t.join(Duration::from_secs(10));
        }
        if let Some(t) = lock(&i.mic_thread).take() {
            t.join(Duration::from_secs(5));
        }
        drop(lock(&i.server).take());
        drop(lock(&i.updater).take());
        if restore_native {
            self::restore_native(&i.platform);
        }
    }

    fn on_suspend(&self) {
        log::info!(target: "engine", "going to sleep");
        self.0.suspended.store(true, Ordering::SeqCst);
    }

    fn on_resume(&self) { self.0.on_resume(); }
}

/// Removes the session's stop callback when the session ends.
struct StopRegistration<'a>(&'a Inner);

impl Drop for StopRegistration<'_> {
    fn drop(&mut self) { drop(lock(&self.0.on_stop).take()); }
}

impl Inner {
    fn stopping(&self) -> bool { self.stopping.load(Ordering::SeqCst) }

    fn signal(&self, f: impl FnOnce(&mut Signals)) {
        f(&mut lock(&self.signals));
        self.signaled.notify_all();
    }

    /// Waits until `ready` (or the timeout) and returns the signals, still locked.
    fn wait_signals(&self, timeout: Option<Duration>, ready: impl Fn(&Signals) -> bool) -> MutexGuard<'_, Signals> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut s = lock(&self.signals);
        while !ready(&s) {
            s = match deadline {
                None => self.signaled.wait(s).unwrap_or_else(PoisonError::into_inner),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        break;
                    }
                    self.signaled.wait_timeout(s, d - now).unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
        s
    }

    fn running(&self) -> bool { lock(&self.signals).running }

    /// Waits for a changed mic (consumed) or the stop.
    fn wait_mic_changed(&self, timeout: Duration) {
        let mut s = self.wait_signals(Some(timeout), |s| s.mic_changed || s.stop);
        s.mic_changed = false;
    }

    /// Runs `f` when the service stops, at once if it is stopping already; until the registration is dropped.
    fn register_on_stop(&self, f: Box<dyn FnOnce() + Send>) -> StopRegistration<'_> {
        let mut slot = lock(&self.on_stop);
        if self.stopping() {
            drop(slot);
            f();
        } else {
            *slot = Some(f);
        }
        StopRegistration(self)
    }

    fn set_state(&self, state: ServiceState, detail: &str) {
        let Some(relaunch) = lock(&self.guarded).state.set(state, detail) else { return };
        log::info!(target: "engine", "state {state:?} {detail}");
        self.signal(|s| s.running = state == ServiceState::Running);
        if relaunch {
            // Reopens the app if it closed for an update, once the outcome is known, so it can show it.
            thread::spawn(updater::relaunch_app);
        }
        if let Some(status) = self.status.get() {
            status.broadcast(state, detail);
        }
    }

    fn start_running(self: &Arc<Self>) {
        let status = self.status.get().cloned();
        *lock(&self.updater) = Some(Arc::new(Updater::new(move || {
            if let Some(s) = &status {
                s.broadcast_update();
            }
        })));
        // A device removed in Settings must also lose its hidden twin on the other adapter.
        *lock(&self.removed_watch) = Some(radio_driver::watch_removed_bluetooth_devices(|id| {
            let forgotten = radio_driver::forget_twins_of_removed(id);
            if forgotten > 0 {
                log::info!(target: "radio", "{id} was removed: forgot {forgotten} hidden nodes of the same device");
            }
            Ok(())
        }));
        if let Some(mic) = self.mic_pipe.get()
            && let Err(e) = mic.run(&self.stop)
        {
            log::warn!(target: "pipe", "mic pipe not served: {e}");
        }
        if let Err(e) = self.aap_pipe.run(&self.stop) {
            log::warn!(target: "pipe", "AAP pipe not served: {e}");
        }
        // Windows' own advert watcher may hear nothing (it aborts at once on some Windows builds)
        // while every advert passes here: the app gets the AirPods' adverts from the service too.
        if let Some(status) = self.status.get().cloned() {
            let (adverts, queued) = mpsc::sync_channel::<Vec<u8>>(ADVERT_QUEUE);
            self.hci.set_on_advert(Arc::new(move |address, kind, rssi, data| {
                let _ = adverts.try_send(wair_ipc::status::encode_advert(address, kind, rssi, data));
            }));
            let stop = self.stop.clone();
            Joinable::spawn("adverts", move || {
                while !stop.is_cancelled() {
                    match queued.recv_timeout(Duration::from_secs(1)) {
                        Ok(m) => status.broadcast_message(&m),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        }
        let me = self.clone();
        *lock(&self.supervisor) = Joinable::spawn("supervisor", move || supervise(&me));
        let me = self.clone();
        *lock(&self.mic_thread) = Joinable::spawn("mic", move || me.serve_mic());
        // Every 30 s, first after 30 s.
        let me = self.clone();
        Joinable::spawn("restore unused", move || {
            while !me.stop.wait(Duration::from_secs(30)) {
                me.restore_unused_now();
            }
        });
    }

    fn restore_unused_now(&self) {
        let _bind = lock(&self.bind_lock);
        if self.stopping() {
            return;
        }
        restore_unused(&self.platform);
    }

    /// After a wake, re-plugs the virtual adapter: always for a Realtek one, else only if the
    /// adapter lost its firmware: commands go unanswered, or it reports a hardware error or
    /// another firmware version.
    fn on_resume(self: &Arc<Self>) {
        if !self.suspended.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(watched) = lock(&self.link).clone() else {
            log::info!(target: "engine", "resumed from sleep: no session running");
            return;
        };
        if self.hci.manufacturer() == Some(REALTEK_MANUFACTURER) {
            // Realtek controllers drop their firmware in sleep unless armed for remote wake, which WinUSB
            // does not do, and still answer from ROM: Realtek's driver loads it again on a fresh virtual adapter.
            log::info!(target: "engine", "resumed from sleep: Realtek adapter, plugging the virtual adapter in again");
            self.resume_restart.store(true, Ordering::SeqCst);
            watched.dispose();
            return;
        }
        log::info!(target: "engine", "resumed from sleep: watching the adapter for {} s", RESUME_WATCH.as_secs());
        let until = Instant::now() + RESUME_WATCH;
        let trouble = Arc::new(Trouble::default());
        let listener: Arc<dyn ProxyListener> = trouble.clone();
        self.hci.add_listener(listener.clone());
        let me = self.clone();
        thread::spawn(move || {
            let is_watched = || lock(&me.link).as_ref().is_some_and(|l| Arc::ptr_eq(l, &watched));
            let mut replugged = false;
            while Instant::now() < until && !me.stopping() && is_watched() {
                let unanswered = me.hci.unanswered_ms();
                let reason = lock(&trouble.0)
                    .clone()
                    .or_else(|| (unanswered > UNANSWERED_LIMIT_MS).then(|| format!("a command unanswered for {unanswered} ms")));
                if let Some(reason) = reason {
                    log::info!(target: "engine", "after the wake: {reason}: plugging the virtual adapter in again");
                    me.resume_restart.store(true, Ordering::SeqCst);
                    watched.dispose();
                    replugged = true;
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
            if !replugged {
                log::info!(target: "engine", "{}", if is_watched() { "after the wake: the adapter kept its state" } else { "after the wake: the session ended" });
            }
            me.hci.remove_listener(&listener);
        });
    }

    /// Sets the pair the mic is for. A Windows name (not `reported` by the AirPods) is used only
    /// for a pair without a known name, so the mic's name and its Windows endpoint do not flip on
    /// every connect.
    fn set_mic(&self, address: u64, name: &str, reported: bool, hd: bool) {
        if address == 0 {
            self.clear_mic();
            return;
        }
        let p = &self.platform;
        let name = if reported { name.to_owned() } else { known_mic_name(p, address).unwrap_or_else(|| name.to_owned()) };
        let wanted = MicWanted { address, name, hd };
        let same_mic;
        {
            let mut g = lock(&self.guarded);
            if g.mic_wanted.as_ref() == Some(&wanted) {
                return;
            }
            same_mic = g.mic_wanted.as_ref().is_some_and(|old| old.address == address);
            log::info!(
                target: "mic",
                "pair {address:012X} \"{}\"{}{}",
                wanted.name,
                if reported { "" } else { " (Windows name)" },
                if hd { ", HD voice" } else { "" }
            );
            let stored = p
                .write_qword("", MIC_ADDRESS, address)
                .and_then(|()| p.write_string("", MIC_NAME, &wanted.name))
                .and_then(|()| if hd { p.write_dword("", MIC_HD, 1) } else { p.delete_value("", MIC_HD) });
            if let Err(e) = stored {
                log::warn!(target: "mic", "pair not stored: {e}");
            }
            g.mic_wanted = Some(wanted);
        }
        if same_mic && self.mic_capturing() {
            // A rename re-plugs the mic, so it waits until no app records from it.
            log::info!(target: "mic", "rename waits until the recording stops");
            return;
        }
        // The mic thread attaches the new mic after the detach.
        self.detach_mic();
        self.signal(|s| s.mic_changed = true);
    }

    /// The attached pair has no wair-pods mic (AirPods without the stereo mic stream): unplug it
    /// and forget the pair.
    fn clear_mic(&self) {
        {
            let mut g = lock(&self.guarded);
            if g.mic_wanted.is_none() {
                return;
            }
            log::info!(target: "mic", "no mic for the attached pair");
            g.mic_wanted = None;
            let p = &self.platform;
            let cleared = p.delete_value("", MIC_ADDRESS).and_then(|()| p.delete_value("", MIC_NAME)).and_then(|()| p.delete_value("", MIC_HD));
            if let Err(e) = cleared {
                log::warn!(target: "mic", "pair not forgotten: {e}");
            }
        }
        self.detach_mic();
        self.signal(|s| s.mic_changed = true);
    }

    fn set_hd_voice(&self, address: u64, on: bool) {
        let p = &self.platform;
        if hd_voice_on(p, address) == on {
            return;
        }
        let name = format!("{address:012X}");
        let stored = if on { p.write_dword(HD_VOICE_KEY, &name, 1) } else { p.delete_value(HD_VOICE_KEY, &name) };
        if let Err(e) = stored {
            log::warn!(target: "hfp", "{name}: HD voice not stored: {e}");
        }
        log::info!(target: "hfp", "{name}: HD voice {}", if on { "on" } else { "off" });
        self.hci.hd_voice_changed(address);
    }

    /// Tells the app the capture state and applies a rename that waited for the recording to stop.
    fn on_capture(self: &Arc<Self>, mic: &MicWanted, capturing: bool) {
        if let Some(pipe) = self.mic_pipe.get() {
            pipe.notify_capture(capturing);
        }
        let renamed = !capturing && lock(&self.guarded).mic_wanted.as_ref().is_some_and(|w| w != mic);
        if renamed {
            // Not on the mic's own URB thread, which the detach ends.
            let me = self.clone();
            thread::spawn(move || {
                me.detach_mic();
                me.signal(|s| s.mic_changed = true);
            });
        }
    }

    fn detach_mic(&self) {
        let (client, port) = {
            let mut g = lock(&self.guarded);
            (g.mic_client.take(), std::mem::take(&mut g.mic_port))
        };
        if port != 0 {
            self.platform.detach(port);
        }
        if let Some((_, c)) = client {
            usbip::close(&c);
        }
    }

    fn mic_capturing(&self) -> bool { lock(&self.mic).as_ref().is_some_and(|m| m.capturing()) }

    fn next_bus_id(&self) -> String { bus_id(self.bus_ids.fetch_add(1, Ordering::SeqCst) + 1) }

    /// Runs one takeover until the radio or its USB/IP connection goes away; returns why it ended.
    fn run_session(self: &Arc<Self>, id: &str) -> io::Result<String> {
        let p = &self.platform;
        {
            let _bind = lock(&self.bind_lock);
            p.set_stored_instance(id)?;
            p.remember_bound(id)?;
        }
        let wait_free = || {
            self.set_state(ServiceState::Starting, "waiting for the Bluetooth adapter to be free");
            self.wait_retry(Some(Duration::from_secs(5)));
        };
        if let Some(ended) = prepare_adapter(p, id, &|| self.stopping(), &wait_free)? {
            return Ok(ended.to_owned());
        }
        // Forget the native adapter's now hidden audio nodes, or Windows numbers the virtual adapter's
        // twins ("Headphones (2- AirPods Pro)").
        let forgotten = p.forget_hidden_subtree(id, false, true);
        if forgotten > 0 {
            log::info!(target: "radio", "forgot {forgotten} hidden audio device nodes of the adapter's native driver");
        }
        let device = Arc::new(self.open_radio_or_replug(id)?);
        // An open handle would block Windows removing the adapter (driver update, Device Manager,
        // restart): release it and answer only once it is closed.
        let gate: Arc<Mutex<Gate>> = Arc::default();
        let released = Arc::new(Event::default());
        let watch = {
            let (gate, device, released) = (gate.clone(), device.clone(), released.clone());
            radio_driver::watch_removal(device.file(), move || {
                log::info!(target: "radio", "Windows is removing the adapter: letting it go");
                {
                    let mut g = lock(&gate);
                    g.removing = true;
                    match &g.link {
                        None => device.dispose(),
                        Some(link) => link.dispose(),
                    }
                }
                released.wait(Duration::from_secs(10));
            })
        };
        let mut bus = String::new();
        let mut port = 0;
        let result = self.serve_radio(id, &device, &gate, &mut bus, &mut port);
        // Keeps a running resume watch from acting on this session.
        *lock(&self.link) = None;
        // Order matters: closing the handle releases a waiting removal; only then may the watch end, as
        // dropping it waits for the callback.
        {
            let g = lock(&gate);
            if let Some(link) = &g.link {
                link.dispose();
            }
            device.dispose();
        }
        released.set();
        drop(watch);
        result?;
        self.signal(|s| s.running = false);
        self.detach_mic();
        if !self.stopping() {
            // usbip-win2 would otherwise keep reconnecting the broken device on its own.
            if port != 0 {
                p.detach(port);
            }
            let server = lock(&self.server).clone();
            if let Some(server) = server
                && let Err(e) = server.stop_reconnect(&bus)
            {
                log::warn!(target: "usbip", "stop reconnecting {bus}: {e}");
            }
        }
        let link = lock(&gate).link.clone();
        Ok(if self.stopping() {
            STOPPING
        } else {
            match link {
                None => "adapter removed by Windows",
                Some(l) if l.device_lost() => "radio lost",
                Some(_) => "USB/IP connection closed",
            }
        }
        .to_owned())
    }

    /// Attaches the opened radio to usbip-win2 and serves it until it ends.
    fn serve_radio(self: &Arc<Self>, id: &str, device: &Arc<WinUsbDevice>, gate: &Mutex<Gate>, bus: &mut String, port: &mut i32) -> io::Result<()> {
        let p = &self.platform;
        // Forget hidden audio nodes of virtual adapters with another serial; this one's carry the audio
        // endpoints and their settings.
        let suffix = format!(r"\{}", device.serial()).to_uppercase();
        let mut stale = 0;
        for other in p.other_instances(id) {
            if !other.to_uppercase().ends_with(&suffix) {
                stale += p.forget_hidden_subtree(&other, false, true);
            }
        }
        if stale > 0 {
            log::info!(target: "radio", "forgot {stale} hidden audio device nodes of older virtual adapters");
        }
        let server = {
            let mut s = lock(&self.server);
            match &*s {
                Some(server) => server.clone(),
                None => {
                    let server = Arc::new(UsbIpServer::new()?);
                    *s = Some(server.clone());
                    server
                }
            }
        };
        *bus = self.next_bus_id();
        let info = usbip::device_info(bus, device.device_descriptor(), device.config_descriptor(), device.speed());
        let (client, attached) = server.attach(bus, info, &self.stopping)?;
        *port = attached;
        let current = {
            let mut g = lock(gate);
            if !g.removing {
                g.link = Some(RadioLink::new(client, Arc::new(WinUsbRadio(device.clone())), self.hci.clone(), Arc::new(SystemClock))?);
            }
            g.link.clone()
        };
        // None: Windows took the adapter while it was being attached (the connection is dropped).
        let Some(current) = current else { return Ok(()) };
        *lock(&self.link) = Some(current.clone());
        {
            let (me, id, link) = (Arc::downgrade(self), id.to_owned(), Arc::downgrade(&current));
            current.set_reset_requested(move || {
                let Some(me) = me.upgrade() else { return };
                if !allow_adapter_reset(&mut lock(&me.adapter_resets), Instant::now()) {
                    log::warn!(target: "radio", "the driver reset the adapter {MAX_ADAPTER_RESETS} times within 24 h: not resetting the real adapter again");
                    return;
                }
                let (id, link) = (id.clone(), link.clone());
                thread::spawn(move || {
                    // After the reply went out, reset the real USB port as the driver's reset would
                    // natively; the session then restarts on the reset chip.
                    thread::sleep(Duration::from_millis(300));
                    if !me.platform.cycle_port(&id) {
                        log::warn!(target: "radio", "the adapter's USB port could not be reset; plugging the virtual adapter in again");
                        if let Some(link) = link.upgrade() {
                            link.dispose();
                        }
                    }
                });
            });
        }
        // On stop, a clean detach first, which also ends the connection.
        let detach_port = *port;
        let stopped_link = current.clone();
        let _registration = self.register_on_stop(Box::new(move || {
            SystemPlatform.detach(detach_port);
            stopped_link.dispose();
        }));
        self.set_state(ServiceState::Running, "");
        current.run();
        Ok(())
    }

    /// Windows may leave the native driver's stack half removed after the switch (seen on Intel
    /// AX211: opens fail with 433 for minutes, and giving the adapter back then needs a restart). A
    /// re-plug starts the adapter fresh on WinUSB.
    fn open_radio_or_replug(&self, id: &str) -> io::Result<WinUsbDevice> {
        match self.open_radio(id) {
            Ok(d) => Ok(d),
            Err(e) if !self.stopping() => {
                let p = &self.platform;
                log::warn!(
                    target: "radio",
                    "WinUSB did not open (Win32 error {}, {}): re-plugging the adapter",
                    e.raw_os_error().unwrap_or(0),
                    radio_driver::describe_state(id)
                );
                if !p.cycle_port(id) {
                    return Err(e);
                }
                // The adapter stays present until the re-plug takes it away, so that comes first (up to 3 s).
                for _ in 0..12 {
                    if self.stopping() || !p.is_present(id) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
                wait_replugged(p, id, &|| self.stopping());
                self.open_radio(id)
            }
            Err(e) => Err(e),
        }
    }

    /// WinUSB's device interface appears a moment after the bind.
    fn open_radio(&self, id: &str) -> io::Result<WinUsbDevice> {
        let path = radio_driver::device_path(id);
        let serial = radio_serial(id);
        let mut i = 0;
        loop {
            match WinUsbDevice::open(&path, radio_driver::is_function(id), &serial) {
                Ok(d) => return Ok(d),
                Err(e) if i < 30 && !self.stopping() => {
                    if i == 0 {
                        log::info!(target: "radio", "waiting for WinUSB ({})", e.raw_os_error().unwrap_or(0));
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(e),
            }
            i += 1;
        }
    }

    /// Keeps the mic of the wanted pair attached while the radio runs.
    fn serve_mic(self: &Arc<Self>) {
        while !self.stopping() {
            if !self.running() {
                drop(self.wait_signals(None, |s| s.running || s.stop));
                continue;
            }
            let wanted = lock(&self.guarded).mic_wanted.clone();
            let server = lock(&self.server).clone();
            let (Some(wanted), Some(server)) = (wanted, server) else {
                self.wait_mic_changed(Duration::from_secs(5));
                continue;
            };
            if let Err(e) = self.attach_mic(&server, &wanted) {
                log::error!(target: "mic", "attach failed: {e}");
            }
            // Gives Windows a moment to remove a detached device.
            self.wait_mic_changed(Duration::from_secs(2));
        }
    }

    fn attach_mic(self: &Arc<Self>, server: &Arc<UsbIpServer>, wanted: &MicWanted) -> io::Result<()> {
        let p = &self.platform;
        let mic = Arc::new(MicDevice::new(wanted.address, &wanted.name, wanted.hd));
        // Windows keeps the name it saw first for a device; a renamed pair needs its old device nodes removed.
        if p.read_string(MIC_NAMES_KEY, &mic.serial).is_some_and(|old| old != wanted.name) {
            mic_device::forget_devnodes(&mic.serial);
        }
        p.write_string(MIC_NAMES_KEY, &mic.serial, &wanted.name)?;
        let bus = self.next_bus_id();
        let info = usbip::device_info(&bus, &mic.device, &mic.config, 2);
        let (client, port) = server.attach(&bus, info, &self.stopping)?;
        let handle = client.try_clone();
        let id = self.mic_clients.fetch_add(1, Ordering::SeqCst) + 1;
        let current = {
            let mut g = lock(&self.guarded);
            let current = g.mic_wanted.as_ref() == Some(wanted) && self.running() && handle.is_ok();
            if current && let Ok(handle) = handle {
                g.mic_client = Some((id, handle));
                g.mic_port = port;
            }
            current
        };
        if !current {
            // The wanted mic changed while attaching.
            p.detach(port);
            return Ok(());
        }
        let (me, attached) = (Arc::downgrade(self), wanted.clone());
        mic.set_capture_changed(move |capturing| {
            if let Some(me) = me.upgrade() {
                me.on_capture(&attached, capturing);
            }
        });
        *lock(&self.mic) = Some(mic.clone());
        log::info!(target: "mic", "attached \"Headset ({})\" ({})", mic.product, mic.serial);
        mic.serve(client);
        *lock(&self.mic) = None;
        let stale_port = {
            let mut g = lock(&self.guarded);
            if g.mic_client.as_ref().is_some_and(|c| c.0 == id) {
                // Ended on its own (not detached by us): still unplug it so usbip-win2 does not retry.
                g.mic_client = None;
                std::mem::take(&mut g.mic_port)
            } else {
                0
            }
        };
        if stale_port != 0 {
            p.detach(stale_port);
            if let Err(e) = server.stop_reconnect(&bus) {
                log::warn!(target: "usbip", "stop reconnecting {bus}: {e}");
            }
        }
        Ok(())
    }
}

impl Supervised for Arc<Inner> {
    fn stopping(&self) -> bool { Inner::stopping(self) }

    fn guard_tripped(&self) -> bool { flag(&self.platform, GUARD_TRIPPED) }

    fn clear_guard(&self) {
        let _bind = lock(&self.bind_lock);
        set_flag(&self.platform, GUARD_TRIPPED, false);
    }

    fn trip_guard(&self) { set_flag(&self.platform, GUARD_TRIPPED, true) }

    fn usbip_installed(&self) -> bool { self.platform.usbip_installed() }

    fn find(&self) -> Result<String, &'static str> { self.platform.find() }

    fn is_disabled(&self, id: &str) -> bool { self.platform.is_disabled(id) }

    fn set_state(&self, state: ServiceState, detail: &str) { Inner::set_state(self, state, detail) }

    fn wait_retry(&self, timeout: Option<Duration>) -> bool {
        let mut s = self.wait_signals(timeout, |s| s.retry || s.stop);
        std::mem::take(&mut s.retry)
    }

    fn restore_unused(&self) { self.restore_unused_now() }

    fn restore_native(&self) -> bool { restore_native(&self.platform) }

    fn clear_running(&self) { self.signal(|s| s.running = false) }

    fn disable_usbip_shutdown_task(&self) -> io::Result<()> { self.platform.set_usbip_shutdown_task(false) }

    fn run_session(&self, id: &str) -> io::Result<String> { Inner::run_session(self, id) }

    fn take_resume_restart(&self) -> bool { self.resume_restart.swap(false, Ordering::SeqCst) }

    fn now(&self) -> Instant { Instant::now() }
}

impl MicHost for Inner {
    fn mic_capturing(&self) -> bool { Inner::mic_capturing(self) }

    fn mic_push(&self, position: i64, pcm: &[u8]) {
        let mic = lock(&self.mic).clone();
        if let Some(mic) = mic {
            mic.push(position, pcm);
        }
    }

    fn set_mic(&self, address: u64, name: &str, reported: bool, hd: bool) { Inner::set_mic(self, address, name, reported, hd) }
}

impl StatusHost for Inner {
    fn state(&self) -> (ServiceState, String) {
        let g = lock(&self.guarded);
        (g.state.state, g.state.detail.clone())
    }

    fn updater(&self) -> Option<Arc<dyn UpdateControl>> { lock(&self.updater).clone().map(|u| u as Arc<dyn UpdateControl>) }

    /// The app asks to take the adapter over again (after the Guard or when no adapter was found).
    fn retry(&self) {
        log::info!(target: "engine", "retry requested");
        self.signal(|s| s.retry = true);
    }

    fn app_started(&self) {
        if self.mic_capturing() || self.hci.call_audio_active() {
            log::info!(target: "update", "app started during a recording or call: a downloaded update waits for the next start");
            return;
        }
        let updater = lock(&self.updater).clone();
        if let Some(u) = updater {
            u.app_started();
        }
    }

    fn set_hd_voice(&self, address: u64, on: bool) { Inner::set_hd_voice(self, address, on) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};

    /// A system in memory: adapters by instance id, the state values, and every change made.
    #[derive(Default)]
    struct FakePlatform {
        values: Mutex<HashMap<(String, String), Value>>,
        found: Mutex<Option<Result<String, &'static str>>>,
        stored: Mutex<Option<String>>,
        bound: Mutex<Vec<String>>,
        present: Mutex<HashSet<String>>,
        winusb: Mutex<HashSet<String>>,
        needs_restart: Mutex<HashSet<String>>,
        /// Instances whose driver switch fails, or asks for a restart.
        failing: Mutex<HashSet<String>>,
        restart: Mutex<HashSet<String>>,
        cycle_fails: AtomicBool,
        reinstall_fails: AtomicBool,
        others: Mutex<Vec<String>>,
        usbip: AtomicBool,
        log: Mutex<Vec<String>>,
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Value {
        DWord(u32),
        QWord(u64),
        Text(String),
    }

    impl FakePlatform {
        fn new() -> Self {
            let p = Self::default();
            p.usbip.store(true, Ordering::SeqCst);
            p
        }

        fn note(&self, what: String) { self.log.lock().unwrap().push(what); }

        fn log(&self) -> Vec<String> { std::mem::take(&mut *self.log.lock().unwrap()) }

        fn value(&self, sub: &str, name: &str) -> Option<Value> { self.values.lock().unwrap().get(&(sub.to_owned(), name.to_owned())).cloned() }

        fn set(&self, sub: &str, name: &str, v: Value) { self.values.lock().unwrap().insert((sub.to_owned(), name.to_owned()), v); }

        fn adapter(&self, id: &str, present: bool, winusb: bool) {
            if present {
                self.present.lock().unwrap().insert(id.to_owned());
            }
            if winusb {
                self.winusb.lock().unwrap().insert(id.to_owned());
            }
        }
    }

    impl Platform for FakePlatform {
        fn read_dword(&self, sub: &str, name: &str) -> Option<u32> {
            match self.value(sub, name) {
                Some(Value::DWord(v)) => Some(v),
                _ => None,
            }
        }
        fn read_qword(&self, sub: &str, name: &str) -> Option<u64> {
            match self.value(sub, name) {
                Some(Value::QWord(v)) => Some(v),
                _ => None,
            }
        }
        fn read_string(&self, sub: &str, name: &str) -> Option<String> {
            match self.value(sub, name) {
                Some(Value::Text(v)) => Some(v),
                _ => None,
            }
        }
        fn write_dword(&self, sub: &str, name: &str, value: u32) -> io::Result<()> {
            self.set(sub, name, Value::DWord(value));
            Ok(())
        }
        fn write_qword(&self, sub: &str, name: &str, value: u64) -> io::Result<()> {
            self.set(sub, name, Value::QWord(value));
            Ok(())
        }
        fn write_string(&self, sub: &str, name: &str, value: &str) -> io::Result<()> {
            self.set(sub, name, Value::Text(value.to_owned()));
            Ok(())
        }
        fn delete_value(&self, sub: &str, name: &str) -> io::Result<()> {
            self.values.lock().unwrap().remove(&(sub.to_owned(), name.to_owned()));
            Ok(())
        }
        fn find(&self) -> Result<String, &'static str> { self.found.lock().unwrap().clone().unwrap_or(Err(radio_driver::NO_ADAPTER)) }
        fn stored_instance(&self) -> Option<String> { self.stored.lock().unwrap().clone() }
        fn set_stored_instance(&self, id: &str) -> io::Result<()> {
            *self.stored.lock().unwrap() = Some(id.to_owned());
            Ok(())
        }
        fn bound_instances(&self) -> Vec<String> { self.bound.lock().unwrap().clone() }
        fn remember_bound(&self, id: &str) -> io::Result<()> {
            let mut b = self.bound.lock().unwrap();
            if !b.iter().any(|x| x.eq_ignore_ascii_case(id)) {
                b.push(id.to_owned());
            }
            Ok(())
        }
        fn bound_to_win_usb(&self, id: &str) -> bool { self.winusb.lock().unwrap().contains(id) }
        fn is_present(&self, id: &str) -> bool { self.present.lock().unwrap().contains(id) }
        fn is_disabled(&self, _: &str) -> bool { false }
        fn is_on_win_usb(&self, id: &str) -> bool { self.is_present(id) && self.winusb.lock().unwrap().contains(id) }
        fn needs_restart(&self, id: &str) -> bool { self.needs_restart.lock().unwrap().contains(id) }
        fn bind_win_usb(&self, id: &str) -> io::Result<bool> {
            self.note(format!("bind {id}"));
            if self.failing.lock().unwrap().contains(id) {
                return Err(io::Error::other("bind failed"));
            }
            let restart = self.restart.lock().unwrap().contains(id);
            if restart {
                self.needs_restart.lock().unwrap().insert(id.to_owned());
            } else {
                self.winusb.lock().unwrap().insert(id.to_owned());
            }
            Ok(restart)
        }
        fn restore_native(&self, id: &str) -> io::Result<bool> {
            self.note(format!("restore {id}"));
            if self.failing.lock().unwrap().contains(id) {
                return Err(io::Error::other("restore failed"));
            }
            self.winusb.lock().unwrap().remove(id);
            Ok(self.restart.lock().unwrap().contains(id))
        }
        fn cycle_port(&self, id: &str) -> bool {
            self.note(format!("cycle {id}"));
            if self.cycle_fails.load(Ordering::SeqCst) {
                return false;
            }
            // A re-plug starts the driver that was installed.
            if self.needs_restart.lock().unwrap().remove(id) {
                self.winusb.lock().unwrap().insert(id.to_owned());
            }
            true
        }
        fn mark_for_reinstall(&self, id: &str) -> bool {
            self.note(format!("mark {id}"));
            !self.reinstall_fails.load(Ordering::SeqCst)
        }
        fn other_instances(&self, _: &str) -> Vec<String> { self.others.lock().unwrap().clone() }
        fn forget_hidden_subtree(&self, id: &str, include_root: bool, audio_only: bool) -> usize {
            self.note(format!("forget {id} {include_root} {audio_only}"));
            2
        }
        fn carry_le_device_ids(&self) -> io::Result<usize> {
            self.note("carry".into());
            Ok(1)
        }
        fn forget_all_mic_devnodes(&self) { self.note("forget mics".into()); }
        fn usbip_installed(&self) -> bool { self.usbip.load(Ordering::SeqCst) }
        fn set_usbip_shutdown_task(&self, on: bool) -> io::Result<()> {
            self.note(format!("shutdown task {on}"));
            Ok(())
        }
        fn detach(&self, port: i32) { self.note(format!("detach {port}")); }
        fn sleep(&self, _: Duration) {}
    }

    const RADIO: &str = r"USB\VID_0BDA&PID_8771\00E04C000001";
    const OLD: &str = r"USB\VID_8087&PID_0032\5&1&0&7";

    #[test]
    fn hooks_flags() {
        let hooks = ServiceHooks(FakePlatform::new());
        assert!(!hooks.guard_tripped() && !hooks.keep_adapter_on_stop());
        hooks.set_guard_tripped(true);
        hooks.set_keep_adapter_on_stop(true);
        hooks.set_uninstalling(true);
        hooks.set_waits_for_restart(false);
        assert!(hooks.guard_tripped() && hooks.keep_adapter_on_stop());
        let p = &hooks.0;
        assert_eq!(p.value("", "GuardTripped"), Some(Value::DWord(1)));
        assert_eq!(p.value("", "Uninstalling"), Some(Value::DWord(1)));
        assert_eq!(p.value("", "WaitsForRestart"), Some(Value::DWord(0)));
        hooks.set_guard_tripped(false);
        assert!(!hooks.guard_tripped());
        assert_eq!(p.value("", "GuardTripped"), Some(Value::DWord(0)));
        // Only a DWORD 1 is set (`is int v && v == 1`).
        p.set("", "GuardTripped", Value::DWord(2));
        assert!(!hooks.guard_tripped());
        p.set("", "GuardTripped", Value::Text("1".into()));
        assert!(!hooks.guard_tripped());
        hooks.set_usbip_shutdown_task(true);
        assert_eq!(p.log(), ["shutdown task true"]);
    }

    #[test]
    fn hooks_replug_and_status() {
        let hooks = ServiceHooks(FakePlatform::new());
        assert!(!hooks.replug(), "no adapter");
        assert!(hooks.0.log().is_empty());
        *hooks.0.found.lock().unwrap() = Some(Ok(RADIO.into()));
        assert!(hooks.replug());
        assert_eq!(hooks.0.log(), [format!("cycle {RADIO}")]);
        hooks.0.cycle_fails.store(true, Ordering::SeqCst);
        assert!(!hooks.replug());
        assert_eq!(hooks.stored_instance(), None);
        *hooks.0.stored.lock().unwrap() = Some(RADIO.into());
        hooks.0.adapter(RADIO, true, true);
        assert_eq!(hooks.stored_instance().as_deref(), Some(RADIO));
        assert!(hooks.is_present(RADIO) && hooks.is_on_winusb(RADIO));
    }

    #[test]
    fn restore_native_gives_every_adapter_back() {
        let p = FakePlatform::new();
        // Nothing taken over: nothing to do.
        assert!(restore_native(&p));
        assert!(p.log().is_empty());
        // The stored adapter on WinUSB and an older one, both present.
        *p.stored.lock().unwrap() = Some(RADIO.into());
        *p.bound.lock().unwrap() = vec![OLD.into(), RADIO.to_lowercase()];
        p.adapter(RADIO, true, true);
        p.adapter(OLD, true, true);
        p.restart.lock().unwrap().insert(OLD.into());
        assert!(restore_native(&p));
        // The older one needed a restart: re-plugged. The stored one was carried over and restored, no re-plug.
        assert_eq!(p.log(), [format!("restore {OLD}"), format!("cycle {OLD}"), "carry".into(), format!("restore {RADIO}")]);
        assert!(!p.is_on_win_usb(RADIO) && !p.is_on_win_usb(OLD));
        // Already native: nothing more.
        assert!(restore_native(&p));
        assert!(p.log().is_empty());
    }

    #[test]
    fn restore_native_failures_and_unplugged_adapters() {
        let p = FakePlatform::new();
        *p.stored.lock().unwrap() = Some(RADIO.into());
        *p.bound.lock().unwrap() = vec![RADIO.into(), OLD.into()];
        p.adapter(RADIO, true, true);
        p.failing.lock().unwrap().insert(RADIO.into());
        assert!(!restore_native(&p), "the switch failed");
        p.log();
        // Unplugged and still bound to WinUSB: not given back, except on uninstall where it is marked.
        p.failing.lock().unwrap().clear();
        p.present.lock().unwrap().clear();
        p.winusb.lock().unwrap().insert(OLD.into());
        assert!(!restore_native(&p));
        assert!(p.log().is_empty());
        p.set("", "Uninstalling", Value::DWord(1));
        assert!(restore_native(&p));
        assert_eq!(p.log(), [format!("mark {OLD}"), format!("mark {RADIO}")]);
        p.reinstall_fails.store(true, Ordering::SeqCst);
        assert!(!restore_native(&p));
    }

    #[test]
    fn uninstall_forgets_the_virtual_adapter_and_replugs() {
        let p = FakePlatform::new();
        p.set("", "Uninstalling", Value::DWord(1));
        *p.stored.lock().unwrap() = Some(RADIO.into());
        *p.bound.lock().unwrap() = vec![RADIO.into()];
        *p.others.lock().unwrap() = vec![r"USB\VID_0BDA&PID_8771\WPODS0011223344556677".into()];
        p.adapter(RADIO, true, true);
        assert!(restore_native(&p));
        assert_eq!(
            p.log(),
            [
                r"forget USB\VID_0BDA&PID_8771\WPODS0011223344556677 false true".to_owned(),
                "forget mics".into(),
                "carry".into(),
                format!("restore {RADIO}"),
                format!("cycle {RADIO}"),
            ]
        );
    }

    #[test]
    fn restore_unused_keeps_the_adapter_in_use() {
        let p = FakePlatform::new();
        *p.stored.lock().unwrap() = Some(RADIO.into());
        *p.bound.lock().unwrap() = vec![RADIO.into(), OLD.into()];
        p.adapter(RADIO, true, true);
        p.adapter(OLD, true, true);
        restore_unused(&p);
        assert_eq!(p.log(), [format!("restore {OLD}")]);
        // The stored adapter unplugged: nothing, as find picks the next one.
        p.winusb.lock().unwrap().insert(OLD.into());
        p.present.lock().unwrap().remove(RADIO);
        restore_unused(&p);
        assert!(p.log().is_empty());
        // Guard tripped (or no usbip-win2): every adapter goes back.
        p.present.lock().unwrap().insert(RADIO.into());
        p.set("", "GuardTripped", Value::DWord(1));
        restore_unused(&p);
        assert_eq!(p.log(), [format!("restore {RADIO}"), format!("restore {OLD}")]);
    }

    #[test]
    fn prepare_binds_winusb_and_replugs_once() {
        let never = || false;
        // Plain bind.
        let p = FakePlatform::new();
        p.adapter(RADIO, true, false);
        assert_eq!(prepare_adapter(&p, RADIO, &never, &|| panic!("no wait")).unwrap(), None);
        assert_eq!(p.log(), [format!("bind {RADIO}")]);
        // Windows asks for a restart (the adapter is open): one re-plug starts WinUSB.
        let p = FakePlatform::new();
        p.adapter(RADIO, true, false);
        p.restart.lock().unwrap().insert(RADIO.into());
        assert_eq!(prepare_adapter(&p, RADIO, &never, &|| panic!("no wait")).unwrap(), None);
        assert_eq!(p.log(), [format!("bind {RADIO}"), format!("cycle {RADIO}")]);
        // The re-plug is refused: wait for the adapter to be free, then a stop ends it.
        let p = FakePlatform::new();
        p.adapter(RADIO, true, false);
        p.restart.lock().unwrap().insert(RADIO.into());
        p.cycle_fails.store(true, Ordering::SeqCst);
        let waits = Cell::new(0);
        let stop = || waits.get() >= 2;
        assert_eq!(prepare_adapter(&p, RADIO, &stop, &|| waits.set(waits.get() + 1)).unwrap(), Some(STOPPING));
        assert_eq!(waits.get(), 2);
        // A failing bind is an error.
        let p = FakePlatform::new();
        p.adapter(RADIO, true, false);
        p.failing.lock().unwrap().insert(RADIO.into());
        assert!(prepare_adapter(&p, RADIO, &never, &|| {}).is_err());
        // Already on WinUSB: nothing.
        let p = FakePlatform::new();
        p.adapter(RADIO, true, true);
        assert_eq!(prepare_adapter(&p, RADIO, &|| true, &|| {}).unwrap(), None);
        assert!(p.log().is_empty());
    }

    #[test]
    fn state_values() {
        let p = FakePlatform::new();
        assert!(!hd_voice_on(&p, 0x00AA_BBCC_DDEE));
        p.set("HdVoice", "00AABBCCDDEE", Value::DWord(1));
        assert!(hd_voice_on(&p, 0x00AA_BBCC_DDEE));
        assert_eq!(stored_mic(&p), None);
        p.set("", "MicAddress", Value::QWord(0x00AA_BBCC_DDEE));
        p.set("", "MicName", Value::Text("Pods".into()));
        assert_eq!(stored_mic(&p), Some(MicWanted { address: 0x00AA_BBCC_DDEE, name: "Pods".into(), hd: false }));
        p.set("", "MicHd", Value::DWord(1));
        assert!(stored_mic(&p).unwrap().hd);
        p.set("MicNames", "WPODS00AABBCCDDEE", Value::Text("Old name".into()));
        assert_eq!(known_mic_name(&p, 0x00AA_BBCC_DDEE).as_deref(), Some("Old name"));
        assert_eq!(bus_id(7), "1-7");
    }

    #[test]
    fn radio_serial_is_a_hash_of_the_instance() {
        // SHA-256("ABC") = B5D4045C3F466FA9...
        assert_eq!(radio_serial("abc"), "WPODSB5D4045C3F466FA9");
        assert_eq!(radio_serial("ABC"), radio_serial("abc"));
        assert_eq!(radio_serial(RADIO).len(), 5 + 16);
    }

    #[test]
    fn adapter_resets_are_capped_per_day() {
        let mut resets = VecDeque::new();
        let start = Instant::now();
        for i in 0..3 {
            assert!(allow_adapter_reset(&mut resets, start + Duration::from_secs(i)));
        }
        assert!(!allow_adapter_reset(&mut resets, start + Duration::from_secs(3600)));
        assert!(allow_adapter_reset(&mut resets, start + ADAPTER_RESET_WINDOW + Duration::from_secs(1)));
        assert_eq!(resets.len(), 3);
    }

    #[test]
    fn state_cell_relaunches_once() {
        let mut c = StateCell::default();
        assert_eq!(c.set(ServiceState::Starting, ""), None);
        assert_eq!(c.set(ServiceState::Updating, "installing an update"), Some(false));
        assert_eq!(c.set(ServiceState::Starting, ""), Some(false));
        assert_eq!(c.set(ServiceState::Running, ""), Some(true));
        assert_eq!(c.set(ServiceState::Running, ""), None);
        assert_eq!(c.set(ServiceState::Starting, "x"), Some(false));
        assert_eq!(c.set(ServiceState::Native, ""), Some(false));
        assert_eq!((c.state, c.detail.as_str()), (ServiceState::Native, ""));
    }

    /// One takeover: how long it runs, and how it ends.
    enum Session {
        Ran(Duration),
        Resumed(Duration),
        Failed,
    }

    /// A supervisor host on a scripted system; stops once the script ran out.
    struct Script {
        now: Cell<Instant>,
        sessions: RefCell<VecDeque<Session>>,
        finds: RefCell<VecDeque<Result<String, &'static str>>>,
        usbip: RefCell<VecDeque<bool>>,
        guard: Cell<bool>,
        retry_answer: Cell<bool>,
        resumed: Cell<bool>,
        states: RefCell<Vec<(ServiceState, String)>>,
        events: RefCell<Vec<String>>,
        stop: Cell<bool>,
    }

    impl Script {
        fn new() -> Self {
            Self {
                now: Cell::new(Instant::now()),
                sessions: RefCell::default(),
                finds: RefCell::default(),
                usbip: RefCell::default(),
                guard: Cell::new(false),
                retry_answer: Cell::new(false),
                resumed: Cell::new(false),
                states: RefCell::default(),
                events: RefCell::default(),
                stop: Cell::new(false),
            }
        }

        fn sessions(self, s: impl IntoIterator<Item = Session>) -> Self {
            self.sessions.borrow_mut().extend(s);
            self
        }

        fn event(&self, e: &str) { self.events.borrow_mut().push(e.to_owned()); }

        fn states(&self) -> Vec<(ServiceState, String)> {
            let mut s = self.states.borrow().clone();
            s.dedup();
            s
        }
    }

    impl Supervised for Script {
        fn stopping(&self) -> bool { self.stop.get() }
        fn guard_tripped(&self) -> bool { self.guard.get() }
        fn clear_guard(&self) {
            self.event("clear guard");
            self.guard.set(false);
        }
        fn trip_guard(&self) {
            self.event("trip guard");
            self.guard.set(true);
        }
        fn usbip_installed(&self) -> bool { self.usbip.borrow_mut().pop_front().unwrap_or(true) }
        fn find(&self) -> Result<String, &'static str> { self.finds.borrow_mut().pop_front().unwrap_or_else(|| Ok(RADIO.into())) }
        fn is_disabled(&self, _: &str) -> bool { false }
        fn set_state(&self, state: ServiceState, detail: &str) { self.states.borrow_mut().push((state, detail.to_owned())); }
        fn wait_retry(&self, timeout: Option<Duration>) -> bool {
            self.event(&format!("wait {timeout:?}"));
            if self.sessions.borrow().is_empty() && self.finds.borrow().is_empty() && (timeout.is_none() || !self.retry_answer.get()) {
                self.stop.set(true);
                return false;
            }
            self.now.set(self.now.get() + timeout.unwrap_or(Duration::ZERO));
            self.retry_answer.get()
        }
        fn restore_unused(&self) { self.event("restore unused"); }
        fn restore_native(&self) -> bool {
            self.event("restore native");
            true
        }
        fn clear_running(&self) {}
        fn disable_usbip_shutdown_task(&self) -> io::Result<()> { Ok(()) }
        fn run_session(&self, id: &str) -> io::Result<String> {
            assert_eq!(id, RADIO);
            self.set_state(ServiceState::Running, "");
            match self.sessions.borrow_mut().pop_front() {
                Some(Session::Ran(d)) => {
                    self.now.set(self.now.get() + d);
                    Ok("radio lost".into())
                }
                Some(Session::Resumed(d)) => {
                    self.now.set(self.now.get() + d);
                    self.resumed.set(true);
                    Ok("USB/IP connection closed".into())
                }
                Some(Session::Failed) | None => Err(io::Error::other("WinUSB did not open")),
            }
        }
        fn take_resume_restart(&self) -> bool { self.resumed.replace(false) }
        fn now(&self) -> Instant { self.now.get() }
    }

    #[test]
    fn three_short_sessions_trip_the_guard() {
        let s = Script::new().sessions([Session::Ran(Duration::from_secs(5)), Session::Failed, Session::Ran(Duration::from_secs(59))]);
        supervise(&s);
        let events = s.events.borrow().clone();
        assert_eq!(events[..5], ["wait Some(2s)", "wait Some(2s)", "restore native", "trip guard", "wait None"]);
        assert_eq!(
            s.states(),
            [
                (ServiceState::Starting, String::new()),
                (ServiceState::Running, String::new()),
                (ServiceState::Starting, String::new()),
                (ServiceState::Running, String::new()),
                (ServiceState::Starting, String::new()),
                (ServiceState::Running, String::new()),
                (ServiceState::Native, String::new()),
            ]
        );
    }

    #[test]
    fn healthy_sessions_resumes_and_old_failures_do_not_count() {
        let s = Script::new().sessions([
            Session::Failed,
            Session::Ran(Duration::from_secs(60)),
            Session::Resumed(Duration::from_secs(1)),
            Session::Failed,
            Session::Ran(Duration::from_secs(11 * 60)),
            Session::Failed,
            Session::Resumed(Duration::from_secs(2)),
        ]);
        supervise(&s);
        // Failures at 0 s and ~63 s, then the next only after a session of 11 minutes: never 3 within 10.
        assert!(!s.events.borrow().iter().any(|e| e == "trip guard"));
        assert!(s.sessions.borrow().is_empty());
    }

    #[test]
    fn a_tripped_guard_waits_for_the_app() {
        let s = Script::new().sessions([Session::Ran(Duration::from_secs(120))]);
        s.guard.set(true);
        s.retry_answer.set(true);
        supervise(&s);
        let events = s.events.borrow().clone();
        assert_eq!(events[..2], ["wait None", "clear guard"]);
        assert_eq!(s.states()[..3], [(ServiceState::Native, String::new()), (ServiceState::Starting, String::new()), (ServiceState::Running, String::new())]);
        // Stopped while waiting for the app: no takeover.
        let s = Script::new().sessions([Session::Ran(Duration::from_secs(120))]);
        s.guard.set(true);
        s.sessions.borrow_mut().clear();
        supervise(&s);
        assert_eq!(*s.events.borrow(), ["wait None"]);
        assert_eq!(s.states(), [(ServiceState::Native, String::new())]);
    }

    #[test]
    fn no_usbip_or_no_adapter_is_unsupported() {
        let s = Script::new();
        s.usbip.borrow_mut().push_back(false);
        s.finds.borrow_mut().extend([Err(radio_driver::NOT_USB)]);
        supervise(&s);
        assert_eq!(s.events.borrow()[..3], ["restore unused", "wait Some(30s)", "wait Some(10s)"]);
        assert_eq!(s.states()[..2], [(ServiceState::Unsupported, "usbip-missing".into()), (ServiceState::Unsupported, "not-usb".into())]);
    }

    #[test]
    fn the_aap_pipe_opens_channels_on_the_proxy() {
        use crate::hci::proxy::testing::Rig;
        let rig = Rig::new();
        let gone = StopToken::new();
        // No ACL link to the pair: refused at once.
        let (error, channel) = AapHost::open(&*rig.proxy, 0x1122_3344_5566, &gone);
        assert_eq!((error, channel.is_none()), (wair_ipc::error::NOT_CONNECTED, true));
    }

    /// Reads the live system: the stored adapter, the Guard and what `find` picks. Changes nothing.
    #[test]
    #[ignore = "reads this PC's registry and devices"]
    fn reads_the_live_state() {
        let hooks = &HOOKS;
        let id = hooks.stored_instance();
        println!("stored adapter: {id:?}");
        if let Some(id) = &id {
            println!("present {}, on WinUSB {}, serial {}", hooks.is_present(id), hooks.is_on_winusb(id), radio_serial(id));
        }
        println!("guard tripped {}, keep adapter on stop {}", hooks.guard_tripped(), hooks.keep_adapter_on_stop());
        println!("find: {:?}", SystemPlatform.find());
        println!("bound: {:?}", SystemPlatform.bound_instances());
        println!("usbip-win2 installed: {}", SystemPlatform.usbip_installed());
        println!("mic: {:?}", stored_mic(&SystemPlatform));
    }
}
