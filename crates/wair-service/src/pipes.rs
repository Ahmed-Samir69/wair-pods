//! The service's named pipes (`Pipes.cs`): message mode, local interactive users only. The
//! messages are `wair-ipc`'s; what the servers deliver to or need from the engine goes through
//! [`AapHost`], [`MicHost`] and [`StatusHost`].
//!
//! I/O is overlapped, so a read can wait while another thread writes, and a [`StopToken`] (the C#
//! `CancellationToken`) ends every wait.

// The engine (`engine.rs`, ported separately) starts these servers; until then only the tests do.

use std::io;
use std::mem::{size_of, zeroed};
use std::ptr;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wair_ipc::status::{FromService as StatusMessage, ServiceState, ToService as StatusRequest, UpdateInfo, UpdateStatus};
use wair_ipc::{DecodeError, aap, mic};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_OPERATION_ABORTED,
    ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_MESSAGE,
    PIPE_UNLIMITED_INSTANCES,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, INFINITE, SetEvent, SetThreadPriority, THREAD_PRIORITY_HIGHEST, WaitForMultipleObjects,
    WaitForSingleObject,
};

use crate::updater;

/// The pipes' DACL, as `Pipes.Create` builds it with `PipeSecurity`: network logons denied
/// everything; SYSTEM and Administrators full control; interactive users read, write and
/// synchronize (`PipeAccessRights.FullControl` = 0x1F019F, `ReadWrite | Synchronize` = 0x12019B).
pub const PIPE_SDDL: &str = "D:(D;;0x1f019f;;;NU)(A;;0x1f019f;;;SY)(A;;0x1f019f;;;BA)(A;;0x12019b;;;IU)";
/// The inbound buffer of every pipe.
const IN_BUFFER: u32 = 1 << 17;
/// The default outbound buffer: what a write may queue before it waits.
pub const OUT_BUFFER: u32 = 1 << 17;
/// The AAP pipe's small outbound buffer (~12 mic packets): an app reading slower than real time
/// makes the writes wait, so the channel's bounded mic queue drops instead of the pipe holding
/// seconds of audio.
const AAP_OUT_BUFFER: u32 = 4096;
/// How long the app has for its hello on the AAP pipe.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
/// Retry delays when a pipe instance cannot be created: all instances busy, or the name taken by
/// another program with its own access rules.
const BUSY_RETRY: Duration = Duration::from_millis(1000);
const TAKEN_RETRY: Duration = Duration::from_millis(5000);
/// The status pipe's read buffer: every request fits.
const STATUS_BUFFER: usize = 64;

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

fn canceled() -> io::Error { io::Error::new(io::ErrorKind::Interrupted, "the operation was canceled") }

/// A manual-reset event.
struct Event(HANDLE);

// SAFETY: an event handle can be used from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: plain creation; the handle is closed on drop.
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
    }

    fn set(&self) {
        // SAFETY: the handle is open.
        unsafe { SetEvent(self.0) };
    }

    fn is_set(&self) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseHandle(self.0) };
    }
}

/// Cancellation shared between threads (the C# `CancellationToken`): once cancelled it stays so.
#[derive(Clone)]
pub struct StopToken(Arc<Event>);

impl StopToken {
    /// # Panics
    /// When Windows has no event left to create.
    pub fn new() -> Self { Self(Arc::new(Event::new().expect("CreateEventW"))) }

    pub fn cancel(&self) { self.0.set() }

    pub fn is_cancelled(&self) -> bool { self.0.is_set() }

    /// Waits up to `timeout`; true when cancelled meanwhile (`Task.Delay(timeout, stop)`).
    pub fn wait(&self, timeout: Duration) -> bool {
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject((self.0).0, ms) == WAIT_OBJECT_0 }
    }
}

impl Default for StopToken {
    fn default() -> Self { Self::new() }
}

enum Io {
    Done(usize),
    /// A message longer than the buffer.
    More,
}

/// One server instance of a pipe.
pub struct ServerPipe {
    handle: HANDLE,
    /// Set by [`ServerPipe::cancel`]: fails every read and write, now and later.
    cancelled: Event,
}

// SAFETY: a pipe handle can be used from any thread; every call has its own OVERLAPPED and event.
unsafe impl Send for ServerPipe {}
unsafe impl Sync for ServerPipe {}

impl Drop for ServerPipe {
    fn drop(&mut self) {
        // SAFETY: the handle is owned. Closing (not disconnecting) leaves what was written readable
        // by the client, as disposing the C# stream does.
        unsafe { CloseHandle(self.handle) };
    }
}

impl ServerPipe {
    /// A new instance of `\\.\pipe\<name>` (`Pipes.Create`): duplex, overlapped, message mode,
    /// remote clients refused, access as `sddl` says ([`PIPE_SDDL`] for the service's pipes).
    pub fn create(name: &str, sddl: &str, max_instances: u32, out_buffer: u32) -> io::Result<Self> {
        let cancelled = Event::new()?;
        let sddl = wide(sddl);
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: the string is NUL-terminated; the descriptor is freed below.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let path = wide(&format!(r"\\.\pipe\{name}"));
        // SAFETY: path and security attributes are valid for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                max_instances,
                out_buffer,
                IN_BUFFER,
                0,
                &sa,
            )
        };
        let error = io::Error::last_os_error();
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(sd) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(error);
        }
        Ok(Self { handle, cancelled })
    }

    /// Runs one overlapped call and waits for it, for `stop` or for `timeout` (`None` = no limit).
    fn io(&self, stop: Option<&StopToken>, timeout: Option<Duration>, start: impl FnOnce(&mut OVERLAPPED) -> i32) -> io::Result<Io> {
        if self.cancelled.is_set() || stop.is_some_and(StopToken::is_cancelled) {
            return Err(canceled());
        }
        let event = Event::new()?;
        // SAFETY: zero is a valid OVERLAPPED.
        let mut ov: OVERLAPPED = unsafe { zeroed() };
        ov.hEvent = event.0;
        if start(&mut ov) == 0 {
            // SAFETY: reads this thread's last error.
            match unsafe { GetLastError() } {
                // A client connected between CreateNamedPipe and ConnectNamedPipe.
                ERROR_PIPE_CONNECTED => return Ok(Io::Done(0)),
                ERROR_IO_PENDING | ERROR_MORE_DATA => {}
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        let mut events = vec![event.0, self.cancelled.0];
        if let Some(stop) = stop {
            events.push((stop.0).0);
        }
        let ms = timeout.map_or(INFINITE, |t| u32::try_from(t.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1));
        // SAFETY: every event is open. A call that finished wins (lowest index first). Otherwise the
        // call is cancelled and waited for, so the buffer and OVERLAPPED outlive it.
        let wait = unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, ms) };
        if wait != WAIT_OBJECT_0 {
            // SAFETY: cancels only this call.
            unsafe { CancelIoEx(self.handle, &ov) };
        }
        let mut n = 0u32;
        // SAFETY: waits for the call started above.
        if unsafe { GetOverlappedResult(self.handle, &ov, &mut n, 1) } != 0 {
            return Ok(Io::Done(n as usize));
        }
        // SAFETY: reads this thread's last error.
        match unsafe { GetLastError() } {
            ERROR_MORE_DATA => Ok(Io::More),
            ERROR_OPERATION_ABORTED if wait == WAIT_TIMEOUT => Err(io::Error::new(io::ErrorKind::TimedOut, "the operation was canceled")),
            ERROR_OPERATION_ABORTED => Err(canceled()),
            e => Err(io::Error::from_raw_os_error(e as i32)),
        }
    }

    /// Waits for a client.
    pub fn connect(&self, stop: &StopToken) -> io::Result<()> {
        // SAFETY: the OVERLAPPED outlives the call (io waits for it).
        self.io(Some(stop), None, |ov| unsafe { ConnectNamedPipe(self.handle, ov) }).map(|_| ())
    }

    /// Reads one whole message into `buffer`; 0 when the client closed (`Pipes.ReadMessageAsync`).
    /// A message that does not fit is an `InvalidData` error.
    pub fn read_message(&self, buffer: &mut [u8], stop: Option<&StopToken>, timeout: Option<Duration>) -> io::Result<usize> {
        let len = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        // SAFETY: the buffer outlives the call (io waits for it).
        match self.io(stop, timeout, |ov| unsafe { ReadFile(self.handle, buffer.as_mut_ptr(), len, ptr::null_mut(), ov) }) {
            Ok(Io::Done(n)) => Ok(n),
            Ok(Io::More) => Err(io::Error::new(io::ErrorKind::InvalidData, "message too large")),
            Err(e) if matches!(e.raw_os_error(), Some(c) if c == ERROR_BROKEN_PIPE as i32 || c == ERROR_PIPE_NOT_CONNECTED as i32) => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Writes one message; waits while the outbound buffer is full.
    pub fn write(&self, message: &[u8], stop: Option<&StopToken>) -> io::Result<()> {
        let len = u32::try_from(message.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: the message outlives the call (io waits for it).
        match self.io(stop, None, |ov| unsafe { WriteFile(self.handle, message.as_ptr(), len, ptr::null_mut(), ov) })? {
            Io::Done(n) if n == message.len() => Ok(()),
            _ => Err(io::Error::from(io::ErrorKind::WriteZero)),
        }
    }

    /// Ends every read and write on this instance, now and later (what disposing the C# stream does
    /// to the calls waiting on it).
    pub fn cancel(&self) { self.cancelled.set() }
}

/// Cancels a pipe's I/O when dropped, so a helper thread reading it ends on every way out.
struct CancelOnDrop(Arc<ServerPipe>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) { self.0.cancel() }
}

/// Accepts clients of `\\.\pipe\<name>` on a thread of its own until `stop`, serving each on a
/// thread of its own (`Pipes.AcceptAsync`). `out_buffer` is what a write may queue before it waits.
pub fn accept<F>(name: &str, sddl: &'static str, max_instances: u32, out_buffer: u32, stop: &StopToken, serve: F) -> io::Result<JoinHandle<()>>
where
    F: Fn(Arc<ServerPipe>) -> io::Result<()> + Send + Sync + 'static,
{
    let name = name.to_owned();
    let stop = stop.clone();
    let serve = Arc::new(serve);
    thread::Builder::new().name(format!("pipe {name}")).spawn(move || {
        while !stop.is_cancelled() {
            let pipe = match ServerPipe::create(&name, sddl, max_instances, out_buffer) {
                Ok(p) => Arc::new(p),
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
                    // Another program holds this pipe name with its own access rules: retry until it closes it.
                    log::warn!(target: "pipe", "{name}: the pipe name is taken by another program; retrying");
                    if stop.wait(TAKEN_RETRY) {
                        return;
                    }
                    continue;
                }
                Err(_) => {
                    // All instances busy (the single-instance mic pipe is in use): try again shortly.
                    if stop.wait(BUSY_RETRY) {
                        return;
                    }
                    continue;
                }
            };
            if pipe.connect(&stop).is_err() {
                if stop.is_cancelled() {
                    return;
                }
                continue;
            }
            let serve = Arc::clone(&serve);
            let client_name = name.clone();
            // A client the system cannot give a thread is dropped (its pipe closes).
            let _ = thread::Builder::new().name(format!("pipe {name} client")).spawn(move || {
                if let Err(e) = serve(pipe) {
                    log::info!(target: "pipe", "{client_name}: client ended: {e}");
                }
            });
        }
    })
}

/// One AAP channel as the engine (`HciProxy`'s `AapChannel`) hands it to the AAP pipe.
pub trait AapChannel: Send + Sync + 'static {
    /// Blocks for the next message to the app (inbound packets, the channel's end, voice
    /// messages; already encoded); `None` once the channel has ended and its last message was taken.
    fn next_message(&self) -> Option<Vec<u8>>;
    /// The pipe wrote `message`.
    fn sent(&self, message: &[u8]);
}

/// What the AAP pipe needs from the engine (`HciProxy`).
pub trait AapHost: Send + Sync + 'static {
    type Channel: AapChannel;
    /// Opens the AAP channel to `address`: a Win32 error (0 = open, see `wair_ipc::error`) and the
    /// channel. `gone` is cancelled when the app goes away or the service stops meanwhile.
    fn open(&self, address: u64, gone: &StopToken) -> (u32, Option<Arc<Self::Channel>>);
    /// Sends one AAP packet; false when the channel is gone.
    fn send(&self, channel: &Self::Channel, packet: &[u8]) -> bool;
    /// One HD voice message (`aap::VOICE_CONTROL`, `VOICE_DOWNLINK` or `VOICE_SILENCE`).
    fn on_voice_message(&self, channel: &Self::Channel, message: &[u8]);
    /// Closes the channel; its messages then end.
    fn close(&self, channel: &Self::Channel);
}

/// `\\.\pipe\WPods.Aap`: one connection = one AAP channel to one AirPods.
pub struct AapPipeServer<H: AapHost> {
    host: Arc<H>,
}

impl<H: AapHost> AapPipeServer<H> {
    pub fn new(host: Arc<H>) -> Self { Self { host } }

    pub fn run(&self, stop: &StopToken) -> io::Result<JoinHandle<()>> { self.run_on(wair_ipc::AAP_PIPE, PIPE_SDDL, stop) }

    fn run_on(&self, name: &str, sddl: &'static str, stop: &StopToken) -> io::Result<JoinHandle<()>> {
        let host = Arc::clone(&self.host);
        let serve_stop = stop.clone();
        accept(name, sddl, PIPE_UNLIMITED_INSTANCES, AAP_OUT_BUFFER, stop, move |pipe| serve_aap(&host, &pipe, &serve_stop))
    }
}

fn serve_aap<H: AapHost>(host: &Arc<H>, pipe: &Arc<ServerPipe>, stop: &StopToken) -> io::Result<()> {
    let mut buffer = vec![0u8; aap::MAX_PACKET + 16];
    let n = pipe.read_message(&mut buffer, Some(stop), Some(HELLO_TIMEOUT))?;
    let Some(address) = (n == aap::HELLO_LEN).then(|| aap::parse_hello(&buffer[..n])).flatten() else {
        log::warn!(target: "aap", "bad first message ({n} bytes)");
        return Ok(());
    };
    let _end_reads = CancelOnDrop(Arc::clone(pipe));
    // Reads on during the open, so an app that goes away cancels it and leaves the channel free.
    let gone = StopToken::new();
    let (next_tx, next) = mpsc::sync_channel::<io::Result<Vec<u8>>>(0);
    {
        let (pipe, stop, gone) = (Arc::clone(pipe), stop.clone(), gone.clone());
        thread::Builder::new().name("aap pipe reader".into()).spawn(move || {
            let mut buffer = vec![0u8; aap::MAX_PACKET + 16];
            loop {
                let r = pipe.read_message(&mut buffer, Some(&stop), None);
                let end = !matches!(r, Ok(n) if n > 0);
                if end {
                    gone.cancel();
                }
                if next_tx.send(r.map(|n| buffer[..n].to_vec())).is_err() || end {
                    return;
                }
            }
        })?;
    }
    let (error, channel) = host.open(address, &gone);
    if let Err(e) = pipe.write(&aap::FromService::OpenResult(error).encode(), Some(stop)) {
        if let Some(ch) = &channel {
            host.close(ch);
        }
        return Err(e);
    }
    let Some(channel) = channel else {
        return Ok(());
    };
    // Inbound packets and the end of the channel go to the app; the pipe closes after the last
    // message. A thread of its own at the highest priority: on a pool a mic packet sometimes
    // waited tens of ms for a worker.
    let writer = {
        let (pipe, channel) = (Arc::clone(pipe), Arc::clone(&channel));
        thread::Builder::new().name("aap pipe".into()).spawn(move || {
            // SAFETY: the pseudo-handle of this thread.
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            while let Some(m) = channel.next_message() {
                if pipe.write(&m, None).is_err() {
                    break; // the app closed the pipe
                }
                channel.sent(&m);
            }
            pipe.cancel();
        })
    };
    let writer = match writer {
        Ok(w) => w,
        Err(e) => {
            host.close(&channel);
            return Err(e);
        }
    };
    // Pipe closed by either side, or a message too long: the channel closes.
    while let Ok(Ok(m)) = next.recv() {
        if m.is_empty() {
            break;
        }
        match aap::ToService::decode(&m) {
            Ok(aap::ToService::Packet(p)) => {
                if !host.send(&channel, p) {
                    break;
                }
            }
            Ok(_) => host.on_voice_message(&channel, &m),
            Err(_) => break,
        }
    }
    drop(next);
    host.close(&channel);
    let _ = writer.join();
    Ok(())
}

/// What the mic pipe needs from the engine.
pub trait MicHost: Send + Sync + 'static {
    /// Whether an app records from the virtual mic.
    fn mic_capturing(&self) -> bool;
    /// Mono 48 kHz s16le PCM; `position` is the first sample's place on the AirPods' clock.
    fn mic_push(&self, position: i64, pcm: &[u8]);
    /// The pair whose mic to show (address 0 = none).
    fn set_mic(&self, address: u64, name: &str, reported: bool, hd: bool);
}

/// `\\.\pipe\WPods.Mic`: the app's mic PCM and pair, and the capture state back. One client at a time.
pub struct MicPipeServer<H: MicHost> {
    host: Arc<H>,
    client: Mutex<Option<Arc<ServerPipe>>>,
}

impl<H: MicHost> MicPipeServer<H> {
    pub fn new(host: Arc<H>) -> Arc<Self> { Arc::new(Self { host, client: Mutex::new(None) }) }

    pub fn run(self: &Arc<Self>, stop: &StopToken) -> io::Result<JoinHandle<()>> { self.run_on(wair_ipc::MIC_PIPE, PIPE_SDDL, stop) }

    fn run_on(self: &Arc<Self>, name: &str, sddl: &'static str, stop: &StopToken) -> io::Result<JoinHandle<()>> {
        let server = Arc::clone(self);
        let serve_stop = stop.clone();
        accept(name, sddl, 1, OUT_BUFFER, stop, move |pipe| server.serve(&pipe, &serve_stop))
    }

    /// Tells the connected app whether an app records from the mic.
    pub fn notify_capture(&self, capturing: bool) {
        if let Some(c) = lock(&self.client).as_ref() {
            try_send(c, &mic::Capture(capturing).encode());
        }
    }

    fn serve(&self, pipe: &Arc<ServerPipe>, stop: &StopToken) -> io::Result<()> {
        {
            let mut client = lock(&self.client);
            *client = Some(Arc::clone(pipe));
            try_send(pipe, &mic::Capture(self.host.mic_capturing()).encode());
        }
        log::info!(target: "mic", "app connected");
        let result = (|| {
            let mut buffer = vec![0u8; 1 + 8 + mic::MAX_PCM];
            loop {
                let n = pipe.read_message(&mut buffer, Some(stop), None)?;
                if n == 0 {
                    return Ok(());
                }
                let m = &buffer[..n];
                match mic::ToService::decode(m) {
                    Ok(mic::ToService::Pcm { position, pcm }) => self.host.mic_push(position, pcm),
                    Ok(mic::ToService::Device { address, flags, name }) => self.host.set_mic(
                        address,
                        name,
                        flags & mic::FLAG_NAME_REPORTED != 0,
                        flags & mic::FLAG_HD_VOICE != 0,
                    ),
                    // The C# reader decodes an invalid UTF-8 name leniently.
                    Err(DecodeError::BadValue { kind: mic::DEVICE }) => self.host.set_mic(
                        u64::from_le_bytes(m[1..9].try_into().unwrap_or_default()),
                        &String::from_utf8_lossy(&m[10..]),
                        m[9] & mic::FLAG_NAME_REPORTED != 0,
                        m[9] & mic::FLAG_HD_VOICE != 0,
                    ),
                    Err(_) => {}
                }
            }
        })();
        {
            let mut client = lock(&self.client);
            if client.as_ref().is_some_and(|c| Arc::ptr_eq(c, pipe)) {
                *client = None;
            }
        }
        log::info!(target: "mic", "app disconnected");
        result
    }
}

/// Writes one message; a closed pipe is left to the read loop.
fn try_send(pipe: &ServerPipe, m: &[u8]) { let _ = pipe.write(m, None); }

/// The updater as the status pipe drives it (`updater::Updater`).
pub trait UpdateControl: Send + Sync {
    fn info(&self) -> UpdateInfo;
    fn set_auto(&self, on: bool);
    fn check_now(&self);
    fn update_now(&self);
}

/// What the status pipe needs from the engine.
pub trait StatusHost: Send + Sync + 'static {
    /// The service state and its detail.
    fn state(&self) -> (ServiceState, String);
    /// The updater, once the engine made one.
    fn updater(&self) -> Option<Arc<dyn UpdateControl>>;
    fn retry(&self);
    fn app_started(&self);
    fn set_hd_voice(&self, address: u64, on: bool);
}

/// `\\.\pipe\WPods.Service`: the service state and updates for the app, and the app's requests.
pub struct StatusPipeServer<H: StatusHost> {
    host: Arc<H>,
    clients: Mutex<Vec<Arc<ServerPipe>>>,
}

impl<H: StatusHost> StatusPipeServer<H> {
    pub fn new(host: Arc<H>) -> Arc<Self> { Arc::new(Self { host, clients: Mutex::new(Vec::new()) }) }

    pub fn run(self: &Arc<Self>, stop: &StopToken) -> io::Result<JoinHandle<()>> { self.run_on(wair_ipc::STATUS_PIPE, PIPE_SDDL, stop) }

    fn run_on(self: &Arc<Self>, name: &str, sddl: &'static str, stop: &StopToken) -> io::Result<JoinHandle<()>> {
        let server = Arc::clone(self);
        let serve_stop = stop.clone();
        accept(name, sddl, PIPE_UNLIMITED_INSTANCES, OUT_BUFFER, stop, move |pipe| server.serve(&pipe, &serve_stop))
    }

    pub fn broadcast(&self, state: ServiceState, detail: &str) {
        self.broadcast_message(&StatusMessage::State { state, detail: detail.to_owned() }.encode());
    }

    pub fn broadcast_update(&self) { self.broadcast_message(&self.update_message()); }

    /// Sends one encoded message to every app connected.
    pub fn broadcast_message(&self, m: &[u8]) {
        for c in lock(&self.clients).iter() {
            try_send(c, m);
        }
    }

    fn update_message(&self) -> Vec<u8> {
        let info = match self.host.updater() {
            Some(u) => u.info(),
            None => UpdateInfo {
                status: UpdateStatus::Idle,
                auto: updater::auto(),
                checked: false,
                installed: updater::current().to_string(),
                available: String::new(),
                notes_url: String::new(),
                error: String::new(),
            },
        };
        StatusMessage::UpdateInfo(info).encode()
    }

    fn serve(&self, pipe: &Arc<ServerPipe>, stop: &StopToken) -> io::Result<()> {
        {
            let mut clients = lock(&self.clients);
            clients.push(Arc::clone(pipe));
            let (state, detail) = self.host.state();
            try_send(pipe, &StatusMessage::State { state, detail }.encode());
            try_send(pipe, &self.update_message());
        }
        let result = (|| {
            let mut buffer = [0u8; STATUS_BUFFER];
            loop {
                let n = pipe.read_message(&mut buffer, Some(stop), None)?;
                if n == 0 {
                    return Ok(());
                }
                match StatusRequest::decode(&buffer[..n]) {
                    Ok(StatusRequest::Retry) => self.host.retry(),
                    Ok(StatusRequest::SetAutoUpdate(on)) => {
                        if let Some(u) = self.host.updater() {
                            u.set_auto(on);
                        }
                    }
                    Ok(StatusRequest::CheckUpdate) => {
                        if let Some(u) = self.host.updater() {
                            u.check_now();
                        }
                    }
                    Ok(StatusRequest::UpdateNow) => {
                        if let Some(u) = self.host.updater() {
                            u.update_now();
                        }
                    }
                    Ok(StatusRequest::AppStarted) => self.host.app_started(),
                    Ok(StatusRequest::SetHdVoice { address, on }) => self.host.set_hd_voice(address, on),
                    Err(_) => {}
                }
            }
        })();
        lock(&self.clients).retain(|c| !Arc::ptr_eq(c, pipe));
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, PeekNamedPipe, SetNamedPipeHandleState};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);
    /// [`PIPE_SDDL`] plus full control for the pipe's owner: the service runs as SYSTEM, which may
    /// create further instances; an unelevated test needs that right for itself.
    const TEST_SDDL: &str = "D:(D;;0x1f019f;;;NU)(A;;0x1f019f;;;SY)(A;;0x1f019f;;;BA)(A;;0x12019b;;;IU)(A;;0x1f019f;;;OW)";

    fn unique(tag: &str) -> String { format!("wair-service-test-{}-{tag}", std::process::id()) }

    fn eventually(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !f() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// The app's end of a pipe, opened as `wair-win`'s client opens it.
    struct Client(HANDLE);

    impl Drop for Client {
        fn drop(&mut self) { unsafe { CloseHandle(self.0) }; }
    }

    impl Client {
        fn try_open(name: &str) -> io::Result<Self> {
            let path = wide(&format!(r"\\.\pipe\{name}"));
            // Read/write data and attributes plus SYNCHRONIZE: what the ACL grants interactive users.
            let h = unsafe { CreateFileW(path.as_ptr(), 0x0010_0183, 0, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut()) };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let c = Client(h);
            let mode = PIPE_READMODE_MESSAGE;
            assert_ne!(unsafe { SetNamedPipeHandleState(c.0, &mode, ptr::null(), ptr::null()) }, 0);
            Ok(c)
        }

        /// Opens once the server has an instance waiting.
        fn open(name: &str) -> Self {
            let deadline = Instant::now() + WAIT;
            loop {
                match Self::try_open(name) {
                    Ok(c) => return c,
                    Err(e)
                        if matches!(e.raw_os_error(), Some(c) if c == ERROR_FILE_NOT_FOUND as i32 || c == ERROR_PIPE_BUSY as i32)
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("open {name}: {e}"),
                }
            }
        }

        fn send(&self, m: &[u8]) {
            let mut n = 0;
            let ok = unsafe { WriteFile(self.0, m.as_ptr(), m.len() as u32, &mut n, ptr::null_mut()) };
            assert_ne!(ok, 0, "{}", io::Error::last_os_error());
            assert_eq!(n as usize, m.len());
        }

        /// The next message; an error once the server closed the pipe (109).
        fn recv(&self) -> io::Result<Vec<u8>> {
            let deadline = Instant::now() + WAIT;
            loop {
                let mut avail = 0;
                if unsafe { PeekNamedPipe(self.0, ptr::null_mut(), 0, ptr::null_mut(), &mut avail, ptr::null_mut()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                if avail > 0 {
                    break;
                }
                assert!(Instant::now() < deadline, "no message");
                thread::sleep(Duration::from_millis(2));
            }
            let mut buf = vec![0u8; 1 << 17];
            let mut n = 0;
            if unsafe { ReadFile(self.0, buf.as_mut_ptr(), buf.len() as u32, &mut n, ptr::null_mut()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            buf.truncate(n as usize);
            Ok(buf)
        }

        fn recv_ok(&self) -> Vec<u8> { self.recv().expect("message") }

        fn expect_closed(&self) {
            let e = self.recv().expect_err("closed");
            assert_eq!(e.raw_os_error(), Some(ERROR_BROKEN_PIPE as i32), "{e}");
        }
    }

    #[test]
    fn pipe_has_the_csharp_acl_and_is_served_by_this_process() {
        let name = unique("acl");
        let pipe = ServerPipe::create(&name, PIPE_SDDL, 1, OUT_BUFFER).unwrap();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let r = unsafe {
            GetSecurityInfo(
                pipe.handle,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(r, 0);
        let mut text = ptr::null_mut();
        let ok = unsafe { ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut text, ptr::null_mut()) };
        assert_ne!(ok, 0);
        let len = (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count();
        let sddl = String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) }).unwrap();
        unsafe {
            LocalFree(text.cast());
            LocalFree(sd);
        }
        assert_eq!(sddl.to_ascii_lowercase(), PIPE_SDDL.to_ascii_lowercase());

        let stop = StopToken::new();
        let pipe = Arc::new(pipe);
        let server = Arc::clone(&pipe);
        let s = stop.clone();
        let t = thread::spawn(move || server.connect(&s));
        let client = Client::open(&name);
        t.join().unwrap().unwrap();
        let mut pid = 0;
        assert_ne!(unsafe { GetNamedPipeServerProcessId(client.0, &mut pid) }, 0);
        assert_eq!(pid, std::process::id());
    }

    #[test]
    fn read_message_keeps_boundaries_and_refuses_oversized_ones() {
        let name = unique("read");
        let stop = StopToken::new();
        let pipe = Arc::new(ServerPipe::create(&name, TEST_SDDL, 1, OUT_BUFFER).unwrap());
        let server = Arc::clone(&pipe);
        let s = stop.clone();
        let t = thread::spawn(move || server.connect(&s));
        let client = Client::open(&name);
        t.join().unwrap().unwrap();
        client.send(&[1, 2, 3]);
        client.send(&[4]);
        client.send(&[9; 20]);
        let mut buf = [0u8; 8];
        assert_eq!(pipe.read_message(&mut buf, Some(&stop), None).unwrap(), 3);
        assert_eq!(&buf[..3], &[1, 2, 3]);
        assert_eq!(pipe.read_message(&mut buf, Some(&stop), None).unwrap(), 1);
        let e = pipe.read_message(&mut buf, Some(&stop), None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        // The rest of that message is still there; read it out.
        let mut rest = [0u8; 32];
        assert_eq!(pipe.read_message(&mut rest, Some(&stop), None).unwrap(), 12);
        // A timeout, then a stop, end a waiting read.
        let e = pipe.read_message(&mut buf, Some(&stop), Some(Duration::from_millis(50))).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        let s = stop.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            s.cancel();
        });
        let e = pipe.read_message(&mut buf, Some(&stop), None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        canceller.join().unwrap();
        // The client's close reads as 0.
        let stop = StopToken::new();
        drop(client);
        assert_eq!(pipe.read_message(&mut buf, Some(&stop), None).unwrap(), 0);
    }

    #[test]
    fn stop_ends_the_accept_loop_and_frees_the_name() {
        let name = unique("stop");
        let stop = StopToken::new();
        let t = accept(&name, TEST_SDDL, 1, OUT_BUFFER, &stop, |_| Ok(())).unwrap();
        drop(Client::open(&name)); // an instance exists
        stop.cancel();
        t.join().unwrap();
        eventually("name freed", || {
            matches!(Client::try_open(&name), Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32))
        });
    }

    // AAP

    struct FakeChannel {
        inbound: Mutex<mpsc::Receiver<Vec<u8>>>,
        sent: Mutex<Vec<Vec<u8>>>,
    }

    impl AapChannel for FakeChannel {
        fn next_message(&self) -> Option<Vec<u8>> { lock(&self.inbound).recv().ok() }

        fn sent(&self, message: &[u8]) { lock(&self.sent).push(message.to_vec()); }
    }

    #[derive(Default)]
    struct FakeAap {
        open_error: u32,
        opened: Mutex<Vec<u64>>,
        to_app: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
        channel: Mutex<Option<Arc<FakeChannel>>>,
        packets: Mutex<Vec<Vec<u8>>>,
        voice: Mutex<Vec<Vec<u8>>>,
        closed: AtomicUsize,
    }

    impl AapHost for FakeAap {
        type Channel = FakeChannel;

        fn open(&self, address: u64, _gone: &StopToken) -> (u32, Option<Arc<FakeChannel>>) {
            lock(&self.opened).push(address);
            if self.open_error != 0 {
                return (self.open_error, None);
            }
            let (tx, rx) = mpsc::channel();
            let ch = Arc::new(FakeChannel { inbound: Mutex::new(rx), sent: Mutex::new(Vec::new()) });
            *lock(&self.to_app) = Some(tx);
            *lock(&self.channel) = Some(Arc::clone(&ch));
            (0, Some(ch))
        }

        fn send(&self, _: &FakeChannel, packet: &[u8]) -> bool {
            lock(&self.packets).push(packet.to_vec());
            true
        }

        fn on_voice_message(&self, _: &FakeChannel, message: &[u8]) { lock(&self.voice).push(message.to_vec()); }

        fn close(&self, _: &FakeChannel) {
            self.closed.fetch_add(1, Ordering::SeqCst);
            lock(&self.to_app).take();
        }
    }

    const ADDRESS: u64 = 0x0011_2233_4455;

    #[test]
    fn aap_pipe_opens_exchanges_and_ends_the_channel() {
        let name = unique("aap");
        let host = Arc::new(FakeAap::default());
        let stop = StopToken::new();
        let t = AapPipeServer::new(Arc::clone(&host)).run_on(&name, TEST_SDDL, &stop).unwrap();

        let client = Client::open(&name);
        client.send(&aap::hello(ADDRESS));
        assert_eq!(client.recv_ok(), aap::FromService::OpenResult(0).encode());
        assert_eq!(*lock(&host.opened), [ADDRESS]);

        let packet = [0x04, 0x00, 0x04, 0x00, 0x09, 0x00, 0x0D, 0x02, 0x00, 0x00, 0x00];
        client.send(&aap::ToService::Packet(&packet).encode());
        client.send(&aap::ToService::VoiceControl(true).encode());
        eventually("packet and voice delivered", || lock(&host.packets).len() == 1 && lock(&host.voice).len() == 1);
        assert_eq!(lock(&host.packets)[0], packet);
        assert_eq!(lock(&host.voice)[0], [aap::VOICE_CONTROL, 1]);

        let tx = lock(&host.to_app).clone().unwrap();
        let inbound = aap::FromService::Data(&[1, 2, 3]).encode();
        tx.send(inbound.clone()).unwrap();
        assert_eq!(client.recv_ok(), inbound);
        let ch = lock(&host.channel).clone().unwrap();
        eventually("sent reported", || lock(&ch.sent).len() == 1);

        // The link is lost: the channel's last message, then the pipe closes.
        let ended = aap::FromService::Ended(1167).encode();
        tx.send(ended.clone()).unwrap();
        drop(tx);
        lock(&host.to_app).take();
        assert_eq!(client.recv_ok(), ended);
        client.expect_closed();
        eventually("closed once", || host.closed.load(Ordering::SeqCst) == 1);

        stop.cancel();
        t.join().unwrap();
    }

    #[test]
    fn aap_pipe_closes_the_channel_when_the_app_goes() {
        let name = unique("aap-gone");
        let host = Arc::new(FakeAap::default());
        let stop = StopToken::new();
        let t = AapPipeServer::new(Arc::clone(&host)).run_on(&name, TEST_SDDL, &stop).unwrap();
        let client = Client::open(&name);
        client.send(&aap::hello(ADDRESS));
        assert_eq!(client.recv_ok(), [aap::OPEN_RESULT, 0, 0, 0, 0]);
        drop(client);
        eventually("closed", || host.closed.load(Ordering::SeqCst) == 1);
        stop.cancel();
        t.join().unwrap();
    }

    #[test]
    fn aap_pipe_refuses_a_bad_hello_and_reports_open_errors() {
        let name = unique("aap-errors");
        let host = Arc::new(FakeAap { open_error: wair_ipc::error::REFUSED, ..FakeAap::default() });
        let stop = StopToken::new();
        let t = AapPipeServer::new(Arc::clone(&host)).run_on(&name, TEST_SDDL, &stop).unwrap();

        let bad = Client::open(&name);
        bad.send(b"XP\0\0\0\0\0\0\0\0");
        bad.expect_closed();
        let long = Client::open(&name);
        long.send(&[b'A', b'P', 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        long.expect_closed();
        assert!(lock(&host.opened).is_empty());

        let refused = Client::open(&name);
        refused.send(&aap::hello(ADDRESS));
        assert_eq!(refused.recv_ok(), aap::FromService::OpenResult(1225).encode());
        refused.expect_closed();
        assert_eq!(host.closed.load(Ordering::SeqCst), 0);

        stop.cancel();
        t.join().unwrap();
    }

    // Mic

    #[derive(Default)]
    struct FakeMic {
        capturing: AtomicBool,
        pushes: Mutex<Vec<(i64, Vec<u8>)>>,
        mics: Mutex<Vec<(u64, String, bool, bool)>>,
    }

    impl MicHost for FakeMic {
        fn mic_capturing(&self) -> bool { self.capturing.load(Ordering::SeqCst) }

        fn mic_push(&self, position: i64, pcm: &[u8]) { lock(&self.pushes).push((position, pcm.to_vec())); }

        fn set_mic(&self, address: u64, name: &str, reported: bool, hd: bool) {
            lock(&self.mics).push((address, name.to_owned(), reported, hd));
        }
    }

    #[test]
    fn mic_pipe_takes_one_app_at_a_time() {
        let name = unique("mic");
        let host = Arc::new(FakeMic::default());
        host.capturing.store(true, Ordering::SeqCst);
        let stop = StopToken::new();
        let server = MicPipeServer::new(Arc::clone(&host));
        let t = server.run_on(&name, TEST_SDDL, &stop).unwrap();

        let app = Client::open(&name);
        assert_eq!(app.recv_ok(), mic::Capture(true).encode());
        let flags = mic::FLAG_NAME_REPORTED | mic::FLAG_HD_VOICE;
        app.send(&mic::ToService::Device { address: 0xA1B2_C3D4_E5F6, flags, name: "AirPods Pro" }.encode());
        app.send(&mic::ToService::Pcm { position: -48_000, pcm: &[1, 0, 2, 0] }.encode());
        // An invalid UTF-8 name is decoded leniently; unknown kinds and short messages are ignored.
        app.send(&[mic::DEVICE, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF]);
        app.send(&[0x99, 1, 2]);
        app.send(&[mic::PCM, 1]);
        eventually("delivered", || lock(&host.mics).len() == 2 && lock(&host.pushes).len() == 1);
        assert_eq!(lock(&host.mics)[0], (0xA1B2_C3D4_E5F6, "AirPods Pro".to_owned(), true, true));
        assert_eq!(lock(&host.mics)[1], (1, "\u{FFFD}".to_owned(), false, false));
        assert_eq!(lock(&host.pushes)[0], (-48_000, vec![1, 0, 2, 0]));

        server.notify_capture(false);
        assert_eq!(app.recv_ok(), [mic::CAPTURE, 0]);

        // A second app waits for the first to go.
        let busy = Client::try_open(&name).map(|_| ()).unwrap_err();
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY as i32));
        drop(app);
        eventually("client cleared", || lock(&server.client).is_none());
        host.capturing.store(false, Ordering::SeqCst);
        let next = Client::open(&name);
        assert_eq!(next.recv_ok(), mic::Capture(false).encode());
        drop(next);

        stop.cancel();
        t.join().unwrap();
    }

    // Status

    #[derive(Default)]
    struct FakeUpdater {
        calls: Mutex<Vec<String>>,
    }

    fn ready_info() -> UpdateInfo {
        UpdateInfo {
            status: UpdateStatus::Ready,
            auto: true,
            checked: true,
            installed: "0.5.0".into(),
            available: "0.5.1".into(),
            notes_url: "https://example.org/notes".into(),
            error: String::new(),
        }
    }

    impl UpdateControl for FakeUpdater {
        fn info(&self) -> UpdateInfo { ready_info() }

        fn set_auto(&self, on: bool) { lock(&self.calls).push(format!("auto {on}")); }

        fn check_now(&self) { lock(&self.calls).push("check".into()); }

        fn update_now(&self) { lock(&self.calls).push("now".into()); }
    }

    #[derive(Default)]
    struct FakeStatus {
        updater: Option<Arc<FakeUpdater>>,
        calls: Mutex<Vec<String>>,
    }

    impl StatusHost for FakeStatus {
        fn state(&self) -> (ServiceState, String) { (ServiceState::Unsupported, "usbip-missing".into()) }

        fn updater(&self) -> Option<Arc<dyn UpdateControl>> { self.updater.clone().map(|u| u as Arc<dyn UpdateControl>) }

        fn retry(&self) { lock(&self.calls).push("retry".into()); }

        fn app_started(&self) { lock(&self.calls).push("app started".into()); }

        fn set_hd_voice(&self, address: u64, on: bool) { lock(&self.calls).push(format!("hd {address:X} {on}")); }
    }

    #[test]
    fn status_pipe_sends_state_and_updates_and_takes_requests() {
        let name = unique("status");
        let updater = Arc::new(FakeUpdater::default());
        let host = Arc::new(FakeStatus { updater: Some(Arc::clone(&updater)), ..FakeStatus::default() });
        let stop = StopToken::new();
        let server = StatusPipeServer::new(Arc::clone(&host));
        let t = server.run_on(&name, TEST_SDDL, &stop).unwrap();

        let a = Client::open(&name);
        let b = Client::open(&name);
        let state = StatusMessage::State { state: ServiceState::Unsupported, detail: "usbip-missing".into() };
        for c in [&a, &b] {
            assert_eq!(StatusMessage::decode(&c.recv_ok()), Ok(state.clone()));
            assert_eq!(StatusMessage::decode(&c.recv_ok()), Ok(StatusMessage::UpdateInfo(ready_info())));
        }
        for m in [
            StatusRequest::Retry,
            StatusRequest::SetAutoUpdate(false),
            StatusRequest::CheckUpdate,
            StatusRequest::UpdateNow,
            StatusRequest::AppStarted,
            StatusRequest::SetHdVoice { address: 0x40DA_5C66_8CB3, on: true },
        ] {
            a.send(&m.encode());
        }
        // Too short and unknown requests are ignored.
        a.send(&[wair_ipc::status::SET_AUTO_UPDATE]);
        a.send(&[0x99]);
        eventually("requests", || lock(&host.calls).len() == 3 && lock(&updater.calls).len() == 3);
        assert_eq!(*lock(&host.calls), ["retry", "app started", "hd 40DA5C668CB3 true"]);
        assert_eq!(*lock(&updater.calls), ["auto false", "check", "now"]);

        server.broadcast(ServiceState::Native, "");
        server.broadcast_update();
        for c in [&a, &b] {
            assert_eq!(c.recv_ok(), [wair_ipc::status::STATE, 2]);
            assert_eq!(StatusMessage::decode(&c.recv_ok()), Ok(StatusMessage::UpdateInfo(ready_info())));
        }

        // A message longer than any request ends that client only.
        b.send(&[0u8; STATUS_BUFFER + 1]);
        b.expect_closed();
        drop(a);
        eventually("clients removed", || lock(&server.clients).is_empty());
        stop.cancel();
        t.join().unwrap();
    }

    #[test]
    fn status_pipe_without_an_updater_reports_the_installed_version() {
        let name = unique("status-no-updater");
        let host = Arc::new(FakeStatus::default());
        let stop = StopToken::new();
        let server = StatusPipeServer::new(host);
        let t = server.run_on(&name, TEST_SDDL, &stop).unwrap();
        let c = Client::open(&name);
        c.recv_ok();
        let m = c.recv_ok();
        // [0x22, 0, auto, "installed\0\0\0"]
        assert_eq!(&m[..2], &[wair_ipc::status::UPDATE_INFO, 0]);
        assert!(m[2] <= 1);
        assert_eq!(&m[3..], format!("{}\0\0\0", updater::current()).as_bytes());
        drop(c);
        stop.cancel();
        t.join().unwrap();
    }
}
