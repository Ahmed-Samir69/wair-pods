//! The mixer engine (`mixer.cpp`): plays the picked endpoints (loopback for render endpoints)
//! live in the attached pair's A2DP endpoint, or its Hands-Free one while Hands-Free is active, on
//! one real-time engine thread that exists only while there is something to play. The config
//! lock is never held across COM, a wait or the event callback.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::thread::{self, JoinHandle};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{ERROR_NOT_FOUND, HANDLE, PROPERTYKEY, WAIT_FAILED};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AudioSessionDisconnectReason, AudioSessionState,
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, IMMNotificationClient,
    IMMNotificationClient_Impl, eCapture, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::SystemInformation::{CpuSetInformation, GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentThread, INFINITE, SetThreadInformation,
    SetThreadSelectedCpuSets, THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE, ThreadPowerThrottling, WaitForMultipleObjects,
};
use windows::core::{BOOL, Error, GUID, HRESULT, Interface, PCWSTR, Ref, Result, implement, w};

use super::book::EngineOps;
use super::endpoints::{self, Event, WaveFormat, activate, endpoint_id, find_pair_endpoint, init_legacy, init_low_latency, is_own_mic};
use super::fifo::{Fifo, Input, OutputLayout};
use super::format::{Format, soft_clip};
use super::{MicFeed, PairSource};

/// Wait handles left after the wake and render events.
const MAX_SOURCES: usize = 64 - 2;

/// What the engine reports.
pub(crate) enum EngineEvent<'a> {
    /// Re-list the endpoints.
    DevicesChanged,
    /// A source no longer exists in Windows and was dropped.
    SourceGone(&'a str),
}

type Callback = Box<dyn Fn(EngineEvent) + Send + Sync>;

pub(crate) struct SourceEntry {
    id: String,
    /// f32 bits, linear 0..1.
    gain: AtomicU32,
}

impl SourceEntry {
    fn gain(&self) -> f32 { f32::from_bits(self.gain.load(Ordering::Relaxed)) }
}

#[derive(Default)]
struct Config {
    initialized: bool,
    target: u64,
    sources: Vec<Arc<SourceEntry>>,
    /// Target, sources or endpoints changed since the engine last looked.
    reconfigure: bool,
    /// The engine thread reads `reconfigure` again before it exits.
    running: bool,
    /// Newest engine thread.
    thread: Option<JoinHandle<()>>,
}

struct Notifier {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

// SAFETY: MMDevice objects are free-threaded; the client only touches thread-safe state.
unsafe impl Send for Notifier {}

pub(crate) struct EngineShared {
    config: Mutex<Config>,
    /// Wakes the engine thread.
    wake: Arc<Event>,
    /// Held shared while the event callback runs, exclusive to change it.
    callback: RwLock<Option<Callback>>,
    pairs: Arc<dyn PairSource>,
    mic: Option<Arc<dyn MicFeed>>,
    notifier: Mutex<Option<Notifier>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl EngineShared {
    /// Registers for endpoint changes; the callback runs on any thread, must return quickly.
    pub fn init(callback: Callback, pairs: Arc<dyn PairSource>, mic: Option<Arc<dyn MicFeed>>) -> Result<Arc<Self>> {
        let enumerator = endpoints::enumerator()?;
        let shared = Arc::new(Self {
            config: Mutex::default(),
            wake: Arc::new(Event::new()?),
            callback: RwLock::new(Some(callback)),
            pairs,
            mic,
            notifier: Mutex::new(None),
        });
        let client: IMMNotificationClient = Client(Arc::downgrade(&shared)).into();
        // SAFETY: registers a client that lives as long as the registration.
        if let Err(e) = unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
            *shared.callback.write().unwrap_or_else(|e| e.into_inner()) = None;
            return Err(e);
        }
        *lock(&shared.notifier) = Some(Notifier { enumerator, client });
        let mut c = lock(&shared.config);
        c.initialized = true;
        shared.kick(&mut c);
        drop(c);
        Ok(shared)
    }

    /// Stops the engine (all streams, the thread), forgets all sources and the target,
    /// unregisters. After return no further callbacks run.
    pub fn shutdown(&self) {
        let Some(n) = lock(&self.notifier).take() else { return };
        // SAFETY: unregisters the client registered in `init`.
        let _ = unsafe { n.enumerator.UnregisterEndpointNotificationCallback(&n.client) };
        let thread = {
            let mut c = lock(&self.config);
            c.initialized = false;
            c.target = 0;
            c.sources.clear();
            c.reconfigure = false;
            self.wake.set();
            c.thread.take()
        };
        if let Some(t) = thread {
            let _ = t.join();
        }
        // Waits for a callback in flight on a notification thread; later ones see none.
        *self.callback.write().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Under the config lock: flags a change for the engine and wakes it, or starts it when there
    /// may be something to play.
    fn kick(self: &Arc<Self>, c: &mut Config) {
        c.reconfigure = true;
        if !c.initialized {
            return;
        }
        if c.running {
            self.wake.set();
            return;
        }
        if c.target == 0 || c.sources.is_empty() {
            return;
        }
        // The new thread waits for the previous one (exiting or gone).
        let previous = c.thread.take();
        let shared = self.clone();
        match thread::Builder::new().name("mixer engine".into()).spawn(move || engine_main(shared, previous)) {
            Ok(t) => {
                c.thread = Some(t);
                c.running = true;
            }
            Err(e) => log::warn!("mixer: engine thread not started: {e}"),
        }
    }

    /// Never called with the config lock held.
    fn notify(&self, event: EngineEvent) {
        if let Some(cb) = self.callback.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            cb(event);
        }
    }

    fn container(&self, address: u64) -> Option<GUID> { self.pairs.container_id(address) }
}

/// The engine as the bookkeeping drives it.
pub(crate) struct EngineHandle(pub Arc<EngineShared>);

impl EngineOps for EngineHandle {
    fn set_source(&self, id: &str, gain: f32) -> Result<()> {
        let gain = gain.clamp(0.0, 1.0);
        let mut c = lock(&self.0.config);
        if let Some(e) = c.sources.iter().find(|e| e.id == id) {
            e.gain.store(gain.to_bits(), Ordering::Relaxed);
        } else {
            c.sources.push(Arc::new(SourceEntry { id: id.to_string(), gain: AtomicU32::new(gain.to_bits()) }));
            self.0.kick(&mut c);
        }
        Ok(())
    }

    fn remove_source(&self, id: &str) {
        let mut c = lock(&self.0.config);
        if let Some(i) = c.sources.iter().position(|e| e.id == id) {
            c.sources.remove(i);
            self.0.kick(&mut c);
        }
    }

    fn set_target(&self, address: u64) {
        let mut c = lock(&self.0.config);
        if c.target != address {
            c.target = address;
            self.0.kick(&mut c);
        }
    }
}

/// Endpoint notifications: only flag work for the engine thread and never block.
#[implement(IMMNotificationClient)]
struct Client(Weak<EngineShared>);

impl Client {
    fn changed(&self) {
        let Some(s) = self.0.upgrade() else { return };
        s.kick(&mut lock(&s.config));
        s.notify(EngineEvent::DevicesChanged);
    }
}

impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        self.changed();
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        self.changed();
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> Result<()> {
        let Some(s) = self.0.upgrade() else { return Ok(()) };
        // SAFETY: a NUL-terminated string valid during the call.
        let id = unsafe { id.to_string() }.unwrap_or_default();
        let removed = {
            let mut c = lock(&s.config);
            let i = c.sources.iter().position(|e| e.id == id);
            if let Some(i) = i {
                c.sources.remove(i);
            }
            s.kick(&mut c);
            i.is_some()
        };
        if removed {
            s.notify(EngineEvent::SourceGone(&id));
        }
        s.notify(EngineEvent::DevicesChanged);
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> Result<()> { Ok(()) }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, key: &PROPERTYKEY) -> Result<()> {
        if key.fmtid == PKEY_Device_FriendlyName.fmtid
            && key.pid == PKEY_Device_FriendlyName.pid
            && let Some(s) = self.0.upgrade()
        {
            s.notify(EngineEvent::DevicesChanged);
        }
        Ok(())
    }
}

/// Shared by a watch and its COM sinks, which may outlive it by a callback in flight.
struct WatchState {
    wake: Arc<Event>,
    active: AtomicI32,
    /// A session was created: the engine registers for it.
    rescan: AtomicBool,
}

const UNKNOWN: i32 = -1;
const CLOSED: i32 = -2;

/// One watched session's state. It starts unknown; the first state read by the engine counts only
/// if no event came first, and once closed later events are ignored, so the count cannot latch.
struct Counter {
    state: Arc<WatchState>,
    session: AtomicI32,
}

impl Counter {
    fn initialize(&self, state: i32) {
        if self.session.compare_exchange(UNKNOWN, state, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.count(UNKNOWN, state);
        }
    }

    fn close(&self) { self.count(self.session.swap(CLOSED, Ordering::SeqCst), AudioSessionStateExpired.0); }

    fn set(&self, state: i32) {
        let mut previous = self.session.load(Ordering::SeqCst);
        loop {
            if previous == CLOSED {
                return;
            }
            match self.session.compare_exchange_weak(previous, state, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(p) => previous = p,
            }
        }
        self.count(previous, state);
    }

    /// Wakes the engine when the number of active sessions goes from 0 to 1 or from 1 to 0.
    fn count(&self, previous: i32, state: i32) {
        let was = previous == AudioSessionStateActive.0;
        let is = state == AudioSessionStateActive.0;
        if was == is {
            return;
        }
        let now = if is { self.state.active.fetch_add(1, Ordering::SeqCst) + 1 } else { self.state.active.fetch_sub(1, Ordering::SeqCst) - 1 };
        if now == i32::from(is) {
            self.state.wake.set();
        }
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents(Arc<Counter>);

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> Result<()> { Ok(()) }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> Result<()> { Ok(()) }
    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> Result<()> { Ok(()) }
    fn OnChannelVolumeChanged(&self, _: u32, _: *const f32, _: u32, _: *const GUID) -> Result<()> { Ok(()) }
    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> Result<()> { Ok(()) }

    fn OnStateChanged(&self, state: AudioSessionState) -> Result<()> {
        self.0.set(state.0);
        Ok(())
    }

    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> Result<()> {
        self.0.set(AudioSessionStateExpired.0);
        Ok(())
    }
}

#[implement(IAudioSessionNotification)]
struct SessionCreated(Arc<WatchState>);

impl IAudioSessionNotification_Impl for SessionCreated_Impl {
    /// Registering here is not allowed: the engine thread does it.
    fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> Result<()> {
        self.0.rescan.store(true, Ordering::SeqCst);
        self.0.wake.set();
        Ok(())
    }
}

struct Watched {
    instance: String,
    control: IAudioSessionControl,
    events: IAudioSessionEvents,
    counter: Arc<Counter>,
}

impl Watched {
    fn close(self) {
        // SAFETY: unregisters the sink registered on this control.
        let _ = unsafe { self.control.UnregisterAudioSessionNotification(&self.events) };
        self.counter.close();
    }
}

/// Hands-Free active = at least one active session on the pair's Hands-Free capture endpoint (any
/// process, the mixer's own capture included; render sessions never count). Engine thread only.
#[derive(Default)]
struct SessionWatch {
    /// The watched endpoint; empty = none.
    id: String,
    state: Option<Arc<WatchState>>,
    manager: Option<IAudioSessionManager2>,
    created: Option<IAudioSessionNotification>,
    sessions: Vec<Watched>,
}

impl SessionWatch {
    fn active(&self) -> bool { self.state.as_ref().is_some_and(|s| s.active.load(Ordering::SeqCst) > 0) }

    /// On failure the caller disarms.
    fn arm(&mut self, device: &IMMDevice, id: String, wake: &Arc<Event>) -> Result<()> {
        let state = Arc::new(WatchState { wake: wake.clone(), active: AtomicI32::new(0), rescan: AtomicBool::new(false) });
        self.state = Some(state.clone());
        // SAFETY: COM calls on live objects; the sink lives as long as its registration.
        unsafe {
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            self.manager = Some(manager.clone());
            let created: IAudioSessionNotification = SessionCreated(state).into();
            self.created = Some(created.clone());
            manager.RegisterSessionNotification(&created)?;
        }
        // The first GetSessionEnumerator also starts the session notifications.
        self.scan()?;
        self.id = id;
        Ok(())
    }

    /// On failure the caller disarms.
    fn rescan_if_needed(&mut self) -> Result<()> {
        if self.state.as_ref().is_some_and(|s| s.rescan.swap(false, Ordering::SeqCst)) {
            self.scan()?;
        }
        Ok(())
    }

    fn disarm(&mut self) {
        if let (Some(m), Some(c)) = (&self.manager, &self.created) {
            // SAFETY: unregisters the sink registered in `arm`.
            let _ = unsafe { m.UnregisterSessionNotification(c) };
        }
        for s in self.sessions.drain(..) {
            s.close();
        }
        self.created = None;
        self.manager = None;
        self.state = None;
        self.id.clear();
    }

    /// Registers for sessions not yet watched; unregisters those that are gone.
    fn scan(&mut self) -> Result<()> {
        let (Some(manager), Some(state)) = (&self.manager, &self.state) else { return Ok(()) };
        let mut current = Vec::new();
        // SAFETY: COM calls on live objects.
        unsafe {
            let sessions = manager.GetSessionEnumerator()?;
            for i in 0..sessions.GetCount()? {
                let Ok(control) = sessions.GetSession(i) else { continue };
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
                let Ok(instance) = control2.GetSessionInstanceIdentifier() else { continue };
                let instance = endpoints::take_string(instance);
                if let Some(k) = self.sessions.iter().position(|s| s.instance == instance) {
                    current.push(self.sessions.swap_remove(k));
                    continue;
                }
                let counter = Arc::new(Counter { state: state.clone(), session: AtomicI32::new(UNKNOWN) });
                let events: IAudioSessionEvents = SessionEvents(counter.clone()).into();
                if control.RegisterAudioSessionNotification(&events).is_err() {
                    continue;
                }
                if let Ok(s) = control.GetState() {
                    counter.initialize(s.0);
                }
                current.push(Watched { instance, control, events, counter });
            }
        }
        for s in std::mem::replace(&mut self.sessions, current) {
            s.close();
        }
        Ok(())
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) { self.disarm(); }
}

struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: Event,
    /// The stream's format = the endpoint mix format.
    format: WaveFormat,
    /// Its parsed form.
    parsed: Format,
    layout: OutputLayout,
    /// A pass succeeded since it opened.
    rendered: bool,
}

struct Capture {
    /// Holds the stream open.
    _client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Event,
}

/// One open source stream with its FIFO. Engine thread only.
struct Source {
    entry: Arc<SourceEntry>,
    capture: Option<Capture>,
    /// A packet arrived since it opened.
    delivered: bool,
    fifo: Fifo,
    /// The direct source's mic feed.
    mic: Option<Arc<dyn MicFeed>>,
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some(mic) = &self.mic {
            mic.close_direct();
        }
    }
}

impl Source {
    fn pulls(&self) -> bool { self.fifo.pulls() }

    /// Moves every waiting capture packet into the FIFO.
    fn drain(&mut self, format: &Format) -> Result<()> {
        let Some(c) = &self.capture else { return Ok(()) };
        // SAFETY: COM calls on a live stream; the packet is read before it is released.
        unsafe {
            loop {
                if c.capture.GetNextPacketSize()? == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                c.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let bytes = if silent || data.is_null() { &[][..] } else { std::slice::from_raw_parts(data, frames as usize * format.block()) };
                self.fifo.push(Input::Bytes(bytes), frames, silent || data.is_null());
                c.capture.ReleaseBuffer(frames)?;
                self.delivered = true;
            }
        }
    }
}

struct Engine {
    shared: Arc<EngineShared>,
    enumerator: Option<IMMDeviceEnumerator>,
    target: u64,
    output: Option<Output>,
    sources: Vec<(Source, Format)>,
    parked: Vec<Arc<SourceEntry>>,
    output_parked: bool,
    /// The open output is the Hands-Free render endpoint.
    output_hands_free: bool,
    /// The watch's answer when the engine last reconciled.
    want_hands_free: bool,
    /// A stream closed itself or Hands-Free changed: reconcile before waiting again.
    dirty: bool,
    watch: SessionWatch,
    handles: Vec<HANDLE>,
    scratch: Vec<f32>,
}

impl Engine {
    fn run(&mut self) {
        loop {
            let external = {
                let mut c = lock(&self.shared.config);
                if !c.initialized || (!c.reconfigure && !self.dirty && !self.active()) {
                    c.running = false;
                    break;
                }
                std::mem::take(&mut c.reconfigure)
            };
            if external || self.dirty {
                self.dirty = false;
                if self.reconcile_streams(external).is_err() {
                    // E.g. no device enumerator; the next change retries.
                    self.close_all();
                }
                if !self.active() {
                    // Everything closed: exits unless something changed meanwhile.
                    continue;
                }
            }
            // SAFETY: the handles belong to live events of this engine.
            if unsafe { WaitForMultipleObjects(&self.handles, false, INFINITE) } == WAIT_FAILED {
                self.close_all();
                continue;
            }
            self.process();
            self.watch_changes();
        }
        self.close_all();
    }

    fn active(&self) -> bool { self.output.is_some() && !self.sources.is_empty() }

    fn close_all(&mut self) {
        self.sources.clear();
        self.output = None;
        self.handles.clear();
    }

    /// After a wake: registers for new Hands-Free sessions, and has the output switched when
    /// Hands-Free started or ended. A failing watch counts as not active until the next endpoint
    /// change arms it again.
    fn watch_changes(&mut self) {
        if self.watch.rescan_if_needed().is_err() {
            self.watch.disarm();
        }
        if self.watch.active() != self.want_hands_free {
            self.dirty = true;
        }
    }

    /// Watches the target's Hands-Free capture endpoint (re-armed when it appears, disappears or changes).
    fn arm_watch(&mut self, enumerator: &IMMDeviceEnumerator, target: u64) {
        let r = (|| -> Result<()> {
            let device = if target != 0 { find_pair_endpoint(enumerator, self.shared.container(target), eCapture, true)? } else { None };
            let id = device.as_ref().map(endpoint_id).transpose()?.unwrap_or_default();
            if id == self.watch.id {
                return Ok(());
            }
            self.watch.disarm();
            if let Some(d) = device {
                self.watch.arm(&d, id, &self.shared.wake)?;
            }
            Ok(())
        })();
        if r.is_err() {
            self.watch.disarm();
        }
    }

    /// Opens the wanted output kind, else the other one; false when neither is there or opens.
    fn open_output_for(&mut self, enumerator: &IMMDeviceEnumerator, target: u64, hands_free: bool) -> bool {
        for kind in [hands_free, !hands_free] {
            if let Ok(Some(device)) = find_pair_endpoint(enumerator, self.shared.container(target), eRender, kind)
                && self.open_output(&device, kind).is_ok()
            {
                return true;
            }
        }
        false
    }

    /// Brings the streams in line with the configuration. Parked = failed without ever working;
    /// retried only after the next external change, so a broken endpoint cannot make the engine spin.
    fn reconcile_streams(&mut self, external: bool) -> Result<()> {
        if external {
            self.parked.clear();
            self.output_parked = false;
        }
        let (target, entries) = {
            let c = lock(&self.shared.config);
            (c.target, c.sources.clone())
        };
        if target != self.target {
            self.close_all();
            self.target = target;
        }
        self.sources.retain(|(s, _)| entries.iter().any(|e| Arc::ptr_eq(e, &s.entry)));
        if self.enumerator.is_none() {
            self.enumerator = Some(endpoints::enumerator()?);
        }
        let enumerator = self.enumerator.clone().expect("enumerator");
        if external {
            // A direct source has no stream to report its endpoint leaving: closed (still set)
            // when it is no longer ACTIVE, reopened below when it is again.
            self.sources.retain(|(s, _)| !s.pulls() || endpoints::is_active(&enumerator, &s.entry.id));
            self.arm_watch(&enumerator, target);
        }
        let hands_free = self.watch.active();
        self.want_hands_free = hands_free;
        if self.output.is_some() && self.output_hands_free != hands_free {
            // Switch only when the wanted endpoint is there; else stay on the current one. Sources stay open.
            if let Ok(Some(device)) = find_pair_endpoint(&enumerator, self.shared.container(target), eRender, hands_free) {
                self.output = None;
                self.handles.clear();
                // On failure: reopened below.
                let _ = self.open_output(&device, hands_free);
            }
        }
        let mut ready = Vec::new();
        let mut gone = Vec::new();
        if target != 0 && !self.output_parked {
            for entry in &entries {
                let open = self.sources.iter().any(|(s, _)| Arc::ptr_eq(&s.entry, entry));
                if open || self.parked.iter().any(|p| Arc::ptr_eq(p, entry)) {
                    continue;
                }
                match endpoints::device(&enumerator, &entry.id) {
                    Err(e) if e.code() == HRESULT::from_win32(ERROR_NOT_FOUND.0) => gone.push(entry.clone()),
                    // SAFETY: COM call on a live device.
                    Ok(d) if unsafe { d.GetState() }.is_ok_and(|s| s == windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE) => {
                        ready.push((entry.clone(), d))
                    }
                    _ => {}
                }
            }
        }
        self.drop_gone(&gone);
        if self.output.is_none() && !self.output_parked && target != 0 && (!self.sources.is_empty() || !ready.is_empty()) {
            self.output_parked = !self.open_output_for(&enumerator, target, hands_free);
        }
        if self.output.is_some() {
            for (entry, device) in ready {
                if self.sources.len() == MAX_SOURCES {
                    break;
                }
                match self.open_source(&entry, &device) {
                    Ok(s) => self.sources.push(s),
                    // Closed but still set.
                    Err(_) => self.parked.push(entry),
                }
            }
        }
        if !self.active() {
            self.close_all();
            return Ok(());
        }
        let output = self.output.as_ref().expect("output");
        self.handles = vec![self.shared.wake.handle(), output.event.handle()];
        self.handles.extend(self.sources.iter().filter_map(|(s, _)| s.capture.as_ref().map(|c| c.event.handle())));
        Ok(())
    }

    /// Sources whose endpoint Windows no longer knows: dropped from the configuration (if still
    /// the same entry) and reported, outside the lock.
    fn drop_gone(&self, gone: &[Arc<SourceEntry>]) {
        let dropped: Vec<_> = {
            let mut c = lock(&self.shared.config);
            gone.iter()
                .filter(|entry| {
                    let i = c.sources.iter().position(|e| Arc::ptr_eq(e, entry));
                    if let Some(i) = i {
                        c.sources.remove(i);
                    }
                    i.is_some()
                })
                .cloned()
                .collect()
        };
        for entry in dropped {
            self.shared.notify(EngineEvent::SourceGone(&entry.id));
        }
    }

    /// Sources still open (an output switch) are retargeted to the new output.
    fn open_output(&mut self, device: &IMMDevice, hands_free: bool) -> Result<()> {
        let mut client = activate(device)?;
        let mix = WaveFormat::of(&client)?;
        let parsed = mix.parse().filter(|f| f.float).ok_or_else(|| Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT))?;
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        let mut period = init_low_latency(&client, flags, &mix);
        if period == 0 {
            client = activate(device)?;
            period = init_legacy(&client, flags, &mix)?;
        }
        // SAFETY: COM calls on a live client; one period of silence is queued before the start,
        // so the first engine pass has data.
        let (render, event, buffer) = unsafe {
            let buffer = client.GetBufferSize()?;
            let fill = period.max(1).min(buffer);
            let event = Event::new()?;
            client.SetEventHandle(event.handle())?;
            let render: IAudioRenderClient = client.GetService()?;
            render.GetBuffer(fill)?;
            render.ReleaseBuffer(fill, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            (render, event, buffer)
        };
        let fill = period.max(1).min(buffer);
        let layout = OutputLayout { channels: parsed.channels, rate: parsed.rate, period, fill };
        self.scratch = vec![0.0; fill as usize * parsed.channels as usize];
        // SAFETY: COM call on a live client.
        unsafe { client.Start()? };
        self.output = Some(Output { client, render, event, format: mix, parsed, layout, rendered: false });
        self.output_hands_free = hands_free;
        for (s, _) in &mut self.sources {
            s.fifo.retarget(&layout);
        }
        Ok(())
    }

    fn open_source(&mut self, entry: &Arc<SourceEntry>, device: &IMMDevice) -> Result<(Source, Format)> {
        let output = self.output.as_ref().expect("output");
        let layout = output.layout;
        // WPods' mic skips Windows: its PCM comes straight from the app. One direct source at a
        // time (the app feeds one mic); another WPods mic endpoint is captured as usual.
        let direct_open = self.sources.iter().any(|(s, _)| s.pulls());
        if !direct_open
            && let Some(mic) = &self.shared.mic
            && is_own_mic(device, &entry.id)
        {
            mic.open_direct();
            let mut source = Source { entry: entry.clone(), capture: None, delivered: false, fifo: Fifo::default(), mic: Some(mic.clone()) };
            source.fifo.configure_direct(&layout);
            return Ok((source, Format::default()));
        }
        // SAFETY: COM calls on live objects.
        let flow = unsafe { device.cast::<IMMEndpoint>()?.GetDataFlow()? };
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | if flow == eRender { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
        let mut client = activate(device)?;
        let mix = WaveFormat::of(&client)?;
        let device_format = mix.parse();
        let mut format = Format::default();
        let mut period = 0;
        if let Some(df) = device_format
            && df.rate == layout.rate
        {
            // Same rate: the device's own format at its minimum period; channels (if any) are mapped here.
            period = init_low_latency(&client, flags, &mix);
            format = df;
        }
        if period == 0 {
            // Windows converts to the output format (float32, its channels and rate) at the legacy
            // period. Not on Hands-Free: the stream outlives the switch back, so it keeps the
            // device's own rate.
            let mut converted = false;
            if device_format.is_none() || !self.output_hands_free {
                client = activate(device)?;
                format = output.parsed;
                let convert = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                if let Ok(p) = init_legacy(&client, flags | convert, &output.format) {
                    period = p;
                    converted = true;
                }
            }
            if !converted {
                // The device's format; channels mapped here, the rate ratio folded into the interpolator.
                let df = device_format.ok_or_else(|| Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT))?;
                client = activate(device)?;
                period = init_legacy(&client, flags, &mix)?;
                format = df;
            }
        }
        // SAFETY: COM calls on a live client.
        let (capture, event, buffer) = unsafe {
            let buffer = client.GetBufferSize()?;
            let event = Event::new()?;
            client.SetEventHandle(event.handle())?;
            let capture: IAudioCaptureClient = client.GetService()?;
            (capture, event, buffer)
        };
        let mut fifo = Fifo::default();
        fifo.configure(format, period, buffer, &layout);
        // SAFETY: COM call on a live client.
        unsafe { client.Start()? };
        let capture = Capture { _client: client, capture, event };
        Ok((Source { entry: entry.clone(), capture: Some(capture), delivered: false, fifo, mic: None }, format))
    }

    /// After any wake: drains every source, then tops the render buffer up to one period.
    fn process(&mut self) {
        let mut i = 0;
        while i < self.sources.len() {
            let (s, format) = &mut self.sources[i];
            if s.drain(format).is_ok() {
                i += 1;
                continue;
            }
            // Closed but still set (unplugged, invalidated, ...): reopened when its endpoint is
            // ACTIVE; at once if it had worked (e.g. a format change), else after the next change.
            if !s.delivered {
                self.parked.push(s.entry.clone());
            }
            self.sources.remove(i);
            self.dirty = true;
        }
        if self.output.is_some() && self.render().is_err() {
            self.output_parked = !self.output.as_ref().is_some_and(|o| o.rendered);
            self.close_all();
            self.dirty = true;
        }
    }

    fn render(&mut self) -> Result<()> {
        let Some(output) = &mut self.output else { return Ok(()) };
        // SAFETY: COM calls on a live stream; the buffer is `frames` float frames of the output's
        // channels until released.
        unsafe {
            let padding = output.client.GetCurrentPadding()?;
            if padding >= output.layout.fill {
                return Ok(());
            }
            let frames = output.layout.fill - padding;
            let data = output.render.GetBuffer(frames)?;
            let samples = frames as usize * output.layout.channels as usize;
            let out = std::slice::from_raw_parts_mut(data.cast::<f32>(), samples);
            out.fill(0.0);
            for (s, _) in &mut self.sources {
                s.fifo.add(out, frames, &mut self.scratch, s.entry.gain(), s.mic.as_deref());
            }
            for x in out.iter_mut() {
                *x = soft_clip(*x);
            }
            output.render.ReleaseBuffer(frames, 0)?;
        }
        output.rendered = true;
        Ok(())
    }
}

/// Takes the calling thread out of power throttling and keeps it on the performance cores
/// (highest EfficiencyClass); on CPUs whose cores are all one class there is nothing to restrict.
pub(crate) fn use_performance_cores() {
    // SAFETY: plain thread information calls on the current thread with sized buffers.
    unsafe {
        let throttling = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        let _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const throttling).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );
        let mut length = 0u32;
        let _ = GetSystemCpuSetInformation(None, 0, &mut length, None, None);
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        if !GetSystemCpuSetInformation(Some(buffer.as_mut_ptr().cast()), length, &mut length, None, None).as_bool() {
            return;
        }
        let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length as usize);
        let mut ids = Vec::new();
        let mut best = 0u8;
        let mut mixed = false;
        let mut offset = 0usize;
        while offset + size_of::<u32>() * 2 <= bytes.len() {
            let info = std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<SYSTEM_CPU_SET_INFORMATION>());
            if info.Size == 0 {
                break;
            }
            if info.Type == CpuSetInformation {
                let set = info.Anonymous.CpuSet;
                let efficiency = set.EfficiencyClass;
                if !ids.is_empty() && efficiency != best {
                    mixed = true;
                }
                if ids.is_empty() || efficiency > best {
                    best = efficiency;
                    ids.clear();
                }
                if efficiency == best {
                    ids.push(set.Id);
                }
            }
            offset += info.Size as usize;
        }
        if mixed {
            let _ = SetThreadSelectedCpuSets(GetCurrentThread(), &ids);
        }
    }
}

fn engine_main(shared: Arc<EngineShared>, previous: Option<JoinHandle<()>>) {
    if let Some(p) = previous {
        let _ = p.join();
    }
    // SAFETY: COM and MMCSS for this thread, undone before it ends.
    unsafe {
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mut task_index = 0u32;
        let task = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok();
        use_performance_cores();
        if com {
            let mut engine = Engine {
                shared: shared.clone(),
                enumerator: None,
                target: 0,
                output: None,
                sources: Vec::new(),
                parked: Vec::new(),
                output_parked: false,
                output_hands_free: false,
                want_hands_free: false,
                dirty: false,
                watch: SessionWatch::default(),
                handles: Vec::new(),
                scratch: Vec::new(),
            };
            engine.run();
        } else {
            lock(&shared.config).running = false;
        }
        if let Some(task) = task {
            let _ = AvRevertMmThreadCharacteristics(task);
        }
        if com {
            CoUninitialize();
        }
    }
}
