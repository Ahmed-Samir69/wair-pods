//! Client of the service's virtual mic pipe (`VirtualMic.cs`, `\\.\pipe\WPods.Mic`): sends the pair
//! and the mic PCM, receives the capture state. Failures reopen with capped backoff.
//!
//! The pipe itself is the app's ([`MicPipe`], `wair_win::pipe::Pipe` connected to
//! [`wair_ipc::MIC_PIPE`]), so tests run against an in-memory pipe.

use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wair_ipc::mic::{self, ToService};

/// Whether an app records from the virtual mic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureState {
    Idle,
    Capturing,
    /// The virtual mic pipe cannot be opened or its capture state cannot be read.
    Unavailable,
}

/// One connection to the virtual mic pipe, one message per call.
pub trait MicPipe: Send + Sync {
    /// The next whole message; an empty one when the service closed the pipe. An error when the
    /// pipe failed or after [`MicPipe::cancel`].
    fn read(&self) -> io::Result<Vec<u8>>;
    fn write(&self, message: &[u8]) -> io::Result<()>;
    /// Ends a waiting read from any thread; later calls fail.
    fn cancel(&self);
}

/// Opens the pipe (`wair_win::pipe::Pipe::connect(wair_ipc::MIC_PIPE, wair_ipc::SERVICE_NAME)`).
pub type ConnectPipe = Box<dyn Fn() -> io::Result<Arc<dyn MicPipe>> + Send + Sync>;

/// Called with each capture state change, under the virtual mic's lock: must not call back in.
pub type CaptureCallback = Box<dyn Fn(CaptureState) + Send + Sync>;

/// Where the mic pipeline writes: the virtual mic ([`VirtualMic`]).
pub trait MicOutput: Send + Sync {
    /// Starts connecting; returns at once.
    fn open(&self);
    /// Sets the pair shown as "Headset (A2DP, name)", or "Headset (HD, name)" with `hd_voice` (a
    /// model without the stereo mic). `reported`: the name came from the AirPods; a Windows name is
    /// only used for a pair the service has no name for yet. Resent on every reopen.
    fn set_device(&self, address: u64, name: &str, reported: bool, hd_voice: bool);
    /// No virtual mic: the attached pair has neither the stereo mic stream nor HD voice.
    fn clear_device(&self) { self.set_device(0, "", false, false) }
    /// Writes mono 48 kHz s16 PCM (at most 32768 samples) as one message, its first sample at
    /// `position` on the AirPods' clock (48 kHz samples). Dropped while the pipe is closed.
    fn write(&self, pcm: &[i16], position: i64);
}

const MAX_BACKOFF_SHIFT: u32 = 6; // 1 s -> 64 s
pub(crate) const MAX_PCM_SAMPLES: usize = mic::MAX_PCM / 2;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

/// The virtual mic pipe's client. One thread connects, reads the capture state, and reopens.
pub struct VirtualMic {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

struct Shared {
    connect: ConnectPipe,
    state_changed: CaptureCallback,
    /// The reopen backoff's unit (1 s; shorter in tests).
    unit: Duration,
    lock: Mutex<State>,
    wake: Condvar,
}

struct State {
    pipe: Option<Arc<dyn MicPipe>>,
    /// The 0x10 message of the pair the mic is for, sent on every (re)connect.
    device: Option<Vec<u8>>,
    state: Option<CaptureState>,
    failures: u32,
    /// When to connect next; None while open (or before [`MicOutput::open`]).
    reopen_at: Option<Instant>,
    stop: bool,
    /// One PCM message, reused.
    pcm_message: Vec<u8>,
}

impl VirtualMic {
    pub fn new(connect: ConnectPipe, state_changed: CaptureCallback) -> Self {
        Self::with_unit(connect, state_changed, Duration::from_secs(1))
    }

    fn with_unit(connect: ConnectPipe, state_changed: CaptureCallback, unit: Duration) -> Self {
        let mut pcm_message = Vec::with_capacity(9 + mic::MAX_PCM);
        pcm_message.push(mic::PCM);
        let shared = Arc::new(Shared {
            connect,
            state_changed,
            unit,
            lock: Mutex::new(State {
                pipe: None,
                device: None,
                state: None,
                failures: 0,
                reopen_at: None,
                stop: false,
                pcm_message,
            }),
            wake: Condvar::new(),
        });
        Self { shared, thread: Mutex::new(None) }
    }
}

impl MicOutput for VirtualMic {
    fn open(&self) {
        let mut thread = lock(&self.thread);
        if thread.is_some() {
            return;
        }
        lock(&self.shared.lock).reopen_at = Some(Instant::now());
        let shared = self.shared.clone();
        match thread::Builder::new().name("vmic".into()).spawn(move || shared.run()) {
            Ok(t) => *thread = Some(t),
            Err(e) => log::error!(target: "vmic", "thread not started: {e}"),
        }
    }

    fn set_device(&self, address: u64, name: &str, reported: bool, hd_voice: bool) {
        let flags = if reported { mic::FLAG_NAME_REPORTED } else { 0 } | if hd_voice { mic::FLAG_HD_VOICE } else { 0 };
        let message = ToService::Device { address, flags, name }.encode();
        let mut s = lock(&self.shared.lock);
        if s.device.as_deref() == Some(&message[..]) {
            return;
        }
        log::info!(target: "vmic", "device {} \"{name}\"{}", wair_core::mac::format(address), if hd_voice { " (HD voice)" } else { "" });
        s.device = Some(message.clone());
        if let Some(pipe) = s.pipe.clone() {
            self.shared.send_locked(&mut s, &pipe, &message, "device");
        }
    }

    fn write(&self, pcm: &[i16], position: i64) {
        let mut s = lock(&self.shared.lock);
        let Some(pipe) = s.pipe.clone() else { return };
        let pcm = &pcm[..pcm.len().min(MAX_PCM_SAMPLES)];
        let mut message = std::mem::take(&mut s.pcm_message);
        message.truncate(1);
        message.extend_from_slice(&position.to_le_bytes());
        for sample in pcm {
            message.extend_from_slice(&sample.to_le_bytes());
        }
        self.shared.send_locked(&mut s, &pipe, &message, "PCM");
        s.pcm_message = message;
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        {
            let mut s = lock(&self.shared.lock);
            s.stop = true;
            if let Some(pipe) = &s.pipe {
                pipe.cancel();
            }
        }
        self.shared.wake.notify_all();
        // Dropped on its own thread (the last owner went away in a capture callback): no join.
        if let Some(t) = lock(&self.thread).take()
            && t.thread().id() != thread::current().id()
        {
            let _ = t.join();
        }
    }
}

impl Shared {
    /// Connects when due, reads capture states until the pipe fails or the service closes it, then
    /// closes it unless that already happened (which scheduled the reopen).
    fn run(&self) {
        loop {
            {
                let mut s = lock(&self.lock);
                loop {
                    if s.stop {
                        return;
                    }
                    match s.reopen_at {
                        Some(at) if at <= Instant::now() => break,
                        Some(at) => s = self.wake.wait_timeout(s, at - Instant::now()).unwrap_or_else(|e| e.into_inner()).0,
                        None => s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner()),
                    }
                }
                s.reopen_at = None;
            }
            let Some(pipe) = self.connect() else { continue };
            self.read_loop(&pipe);
        }
    }

    fn connect(&self) -> Option<Arc<dyn MicPipe>> {
        let result = (self.connect)();
        let mut s = lock(&self.lock);
        let pipe = match result {
            Ok(pipe) => pipe,
            Err(e) => {
                log::warn!(target: "vmic", "open failed, Win32 error {}", e.raw_os_error().unwrap_or(0));
                self.schedule_reopen_locked(&mut s);
                self.set_state_locked(&mut s, CaptureState::Unavailable);
                return None;
            }
        };
        if s.stop {
            pipe.cancel();
            return None;
        }
        log::info!(target: "vmic", "opened");
        s.pipe = Some(pipe.clone());
        if let Some(device) = s.device.clone() {
            self.send_locked(&mut s, &pipe, &device, "device");
        }
        // The device write failed and closed it.
        s.pipe.as_ref().is_some_and(|p| same(p, &pipe)).then_some(pipe)
    }

    fn read_loop(&self, pipe: &Arc<dyn MicPipe>) {
        let reason = loop {
            match pipe.read() {
                Ok(m) if m.is_empty() => break "pipe closed by the service".to_string(),
                Ok(m) => {
                    let Ok(mic::Capture(capturing)) = mic::Capture::decode(&m) else {
                        log::warn!(target: "vmic", "unknown message kind 0x{:02X} ({} bytes), ignored", m[0], m.len());
                        continue;
                    };
                    let mut s = lock(&self.lock);
                    if !s.pipe.as_ref().is_some_and(|p| same(p, pipe)) {
                        return;
                    }
                    s.failures = 0;
                    self.set_state_locked(&mut s, if capturing { CaptureState::Capturing } else { CaptureState::Idle });
                }
                Err(e) => break format!("read failed: {e}"),
            }
        };
        let mut s = lock(&self.lock);
        if s.pipe.as_ref().is_some_and(|p| same(p, pipe)) {
            log::warn!(target: "vmic", "capture state {reason}; closing");
            self.close_locked(&mut s);
        }
    }

    fn send_locked(&self, s: &mut State, pipe: &Arc<dyn MicPipe>, message: &[u8], what: &str) {
        if let Err(e) = pipe.write(message) {
            log::warn!(target: "vmic", "{what} write failed: {e}; closing");
            self.close_locked(s);
        }
    }

    /// A waiting capture-state read ends with an error; its loop then sees the pipe is no longer
    /// current.
    fn close_locked(&self, s: &mut State) {
        if let Some(pipe) = s.pipe.take() {
            pipe.cancel();
        }
        self.schedule_reopen_locked(s);
        self.set_state_locked(s, CaptureState::Unavailable);
    }

    fn set_state_locked(&self, s: &mut State, state: CaptureState) {
        if s.state == Some(state) {
            return;
        }
        log::info!(target: "vmic", "capture state {} -> {state:?}", s.state.map_or("unknown".to_string(), |s| format!("{s:?}")));
        s.state = Some(state);
        (self.state_changed)(state);
    }

    fn schedule_reopen_locked(&self, s: &mut State) {
        let delay = self.unit * (1 << s.failures);
        log::info!(target: "vmic", "reopen in {} ms", 1000u64 << s.failures);
        s.reopen_at = Some(Instant::now() + delay);
        s.failures = (s.failures + 1).min(MAX_BACKOFF_SHIFT);
        self.wake.notify_all();
    }
}

fn same(a: &Arc<dyn MicPipe>, b: &Arc<dyn MicPipe>) -> bool { std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::mpsc;

    /// An in-memory pipe: the test queues what the service sends and sees what the app wrote.
    #[derive(Default)]
    struct FakePipe {
        inbox: Mutex<VecDeque<io::Result<Vec<u8>>>>,
        arrived: Condvar,
        written: Mutex<Vec<Vec<u8>>>,
        fail_writes: Mutex<bool>,
        cancelled: Mutex<bool>,
    }

    impl FakePipe {
        fn send(&self, m: io::Result<Vec<u8>>) {
            lock(&self.inbox).push_back(m);
            self.arrived.notify_all();
        }

        fn written(&self) -> Vec<Vec<u8>> { lock(&self.written).clone() }
    }

    impl MicPipe for FakePipe {
        fn read(&self) -> io::Result<Vec<u8>> {
            let mut inbox = lock(&self.inbox);
            loop {
                if *lock(&self.cancelled) {
                    return Err(io::Error::from_raw_os_error(995));
                }
                if let Some(m) = inbox.pop_front() {
                    return m;
                }
                inbox = self.arrived.wait_timeout(inbox, Duration::from_millis(5)).unwrap().0;
            }
        }

        fn write(&self, message: &[u8]) -> io::Result<()> {
            if *lock(&self.cancelled) || *lock(&self.fail_writes) {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            lock(&self.written).push(message.to_vec());
            Ok(())
        }

        fn cancel(&self) { *lock(&self.cancelled) = true; }
    }

    struct Harness {
        mic: VirtualMic,
        states: mpsc::Receiver<CaptureState>,
        pipes: mpsc::Receiver<Arc<FakePipe>>,
    }

    /// Each connect takes the next outcome: Some = a new fake pipe, None = refused (error 2).
    fn harness(outcomes: Vec<bool>) -> Harness {
        let (state_tx, states) = mpsc::channel();
        let (pipe_tx, pipes) = mpsc::channel();
        let outcomes = Mutex::new(VecDeque::from(outcomes));
        let pipe_tx = Mutex::new(pipe_tx);
        let connect: ConnectPipe = Box::new(move || {
            if lock(&outcomes).pop_front().unwrap_or(false) {
                let pipe = Arc::new(FakePipe::default());
                lock(&pipe_tx).send(pipe.clone()).unwrap();
                Ok(pipe as Arc<dyn MicPipe>)
            } else {
                Err(io::Error::from_raw_os_error(2))
            }
        });
        let state_tx = Mutex::new(state_tx);
        let mic = VirtualMic::with_unit(connect, Box::new(move |s| lock(&state_tx).send(s).unwrap()), Duration::from_millis(1));
        Harness { mic, states, pipes }
    }

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn sends_the_device_on_connect_and_reports_capture() {
        let h = harness(vec![true]);
        h.mic.set_device(0x0A0B0C0D0E0F, "Test Pods", true, false);
        h.mic.open();
        let pipe = h.pipes.recv_timeout(WAIT).unwrap();
        pipe.send(Ok(mic::Capture(true).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Capturing);
        let written = pipe.written();
        assert_eq!(written[0], ToService::Device { address: 0x0A0B0C0D0E0F, flags: mic::FLAG_NAME_REPORTED, name: "Test Pods" }.encode());
        // Unknown messages are ignored.
        pipe.send(Ok(vec![0x55, 1]));
        pipe.send(Ok(mic::Capture(false).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Idle);
    }

    #[test]
    fn pcm_goes_out_with_its_position_and_is_dropped_while_closed() {
        let h = harness(vec![true]);
        h.mic.write(&[1, 2, 3], 10);
        h.mic.open();
        let pipe = h.pipes.recv_timeout(WAIT).unwrap();
        pipe.send(Ok(mic::Capture(true).encode().to_vec()));
        h.states.recv_timeout(WAIT).unwrap();
        h.mic.write(&[1, -1], -48_000);
        let written = pipe.written();
        assert_eq!(written.len(), 1);
        assert_eq!(written[0], ToService::Pcm { position: -48_000, pcm: &[1, 0, 0xFF, 0xFF] }.encode());
    }

    #[test]
    fn the_same_device_is_sent_once_and_a_change_at_once() {
        let h = harness(vec![true]);
        h.mic.open();
        let pipe = h.pipes.recv_timeout(WAIT).unwrap();
        pipe.send(Ok(mic::Capture(false).encode().to_vec()));
        h.states.recv_timeout(WAIT).unwrap();
        h.mic.set_device(1, "A", false, true);
        h.mic.set_device(1, "A", false, true);
        h.mic.clear_device();
        let written = pipe.written();
        assert_eq!(written.len(), 2);
        assert_eq!(written[0][9], mic::FLAG_HD_VOICE);
        assert_eq!(written[1], ToService::Device { address: 0, flags: 0, name: "" }.encode());
    }

    #[test]
    fn a_failed_open_is_unavailable_and_retried() {
        let h = harness(vec![false, false, true]);
        h.mic.set_device(1, "A", true, false);
        h.mic.open();
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Unavailable);
        let pipe = h.pipes.recv_timeout(WAIT).unwrap();
        pipe.send(Ok(mic::Capture(true).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Capturing);
        assert_eq!(pipe.written().len(), 1, "the device is resent on reopen");
        assert_eq!(lock(&h.mic.shared.lock).failures, 0, "a capture state resets the backoff");
    }

    #[test]
    fn a_closed_pipe_or_failed_write_reopens() {
        let h = harness(vec![true, true, true]);
        h.mic.open();
        let first = h.pipes.recv_timeout(WAIT).unwrap();
        first.send(Ok(mic::Capture(true).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Capturing);
        // The service closes it.
        first.send(Ok(Vec::new()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Unavailable);
        let second = h.pipes.recv_timeout(WAIT).unwrap();
        second.send(Ok(mic::Capture(false).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Idle);
        // A PCM write fails: closed at once, reopened later.
        *lock(&second.fail_writes) = true;
        h.mic.write(&[0; 480], 0);
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Unavailable);
        assert!(*lock(&second.cancelled));
        let third = h.pipes.recv_timeout(WAIT).unwrap();
        third.send(Ok(mic::Capture(true).encode().to_vec()));
        assert_eq!(h.states.recv_timeout(WAIT).unwrap(), CaptureState::Capturing);
    }

    #[test]
    fn the_backoff_doubles_up_to_64_units() {
        let h = harness(vec![]);
        let mut s = lock(&h.mic.shared.lock);
        let mut delays = Vec::new();
        for _ in 0..9 {
            let before = Instant::now();
            h.mic.shared.schedule_reopen_locked(&mut s);
            delays.push((s.reopen_at.unwrap() - before).as_millis());
        }
        assert_eq!(s.failures, MAX_BACKOFF_SHIFT);
        assert!(delays.iter().zip([1, 2, 4, 8, 16, 32, 64, 64, 64]).all(|(d, e)| *d >= e && *d < e + 50), "{delays:?}");
    }
}
