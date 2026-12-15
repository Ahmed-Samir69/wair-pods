//! Conversation awareness on the host (`ConversationDucker.cs`), relative to the default console
//! render endpoint's master volume at the start of the conversation (the "start" volume).
//!
//! The AirPods report a conversation level (AAP 0x4B; Apple captures: 1/2 = a person started
//! speaking, lowest volume; intermediate values = intermediate volume; 8/9 = normal): level 1 or
//! 2 starts an episode and sets start x `duck_percent` / 100 (the pair's "Lower media to" host
//! setting); levels 3..7 step back up toward the start volume ([`RECOVERY`]); 8/9 restore the
//! start volume. The AirPods often stop at an intermediate level and rarely send 8/9, so no new
//! level for 2 s after a 3..7 step also restores; 1/2 cancel that wait. `duck_percent` is read on
//! every change, so moving its slider during an episode re-sets the current level at once. Every
//! change after the first, and the restore, happen only while the volume is still the one set
//! here; a volume the user changed ends the episode and is kept. No episode starts while an app
//! captures from the virtual mic, and one running when capture starts is restored. Also restores
//! when the feature is turned off, the session detaches, and when dropped.
//!
//! [`DuckerMachine`] holds the rules, fed with events and a millisecond clock; the endpoint volume
//! is behind [`EndpointVolume`]. [`ConversationDucker`] runs the machine on its own thread.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use wair_core::device::{Change, DeviceState};
use wair_core::settings::HostSettings;

const LOWEST_LEVEL: u8 = 2;
const LAST_STEP_LEVEL: u8 = 7;
/// No level for this long after a 3..7 step restores.
pub const QUIET_MS: u64 = 2000;
/// The endpoint stores volume in dB steps, so a scalar read back can differ slightly from the one set.
const SAME_VOLUME_TOLERANCE: f32 = 0.005;

/// Share of the way from the ducked volume back to the start volume, indexed by level 0..7 (0
/// unused). Levels 1-2 are the lowest; Apple's captures only say intermediate values are
/// intermediate volumes, so the five values between the floor (2) and normal (8) get equal steps
/// of 1/6: every reported step is the same small rise, so the return sounds gradual and never
/// jumps. Linear in the endpoint's scalar volume, which already follows Windows' audio taper.
pub const RECOVERY: [f32; 8] = [0.0, 0.0, 0.0, 1.0 / 6.0, 2.0 / 6.0, 3.0 / 6.0, 4.0 / 6.0, 5.0 / 6.0];

/// The default console render endpoint's master volume (scalar, 0..1).
pub trait EndpointVolume: Send {
    /// Opens the current default endpoint's volume, kept until [`EndpointVolume::close`]; false
    /// when there is none.
    fn open(&mut self) -> bool;
    /// The opened endpoint's volume; `None` when unreadable.
    fn get(&mut self) -> Option<f32>;
    /// Sets the opened endpoint's volume; false when refused.
    fn set(&mut self, level: f32) -> bool;
    fn close(&mut self);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    None,
    /// A level 1..7.
    Level(u8),
    Restore,
    /// No level for [`QUIET_MS`] after a 3..7 step.
    Quiet,
}

/// What a session event says, taken from the pair's [`DeviceState`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConversationReport {
    pub level: Option<u8>,
    pub awareness: Option<bool>,
}

impl From<&DeviceState> for ConversationReport {
    fn from(s: &DeviceState) -> Self { Self { level: s.conversation_level, awareness: s.conversation_awareness() } }
}

/// The ducking rules. Event methods only record (the latest request wins); [`DuckerMachine::run`]
/// acts on the endpoint.
pub struct DuckerMachine {
    /// The attached pair.
    address: Option<u64>,
    /// The attached pair's `duck_percent` host setting, as last fed.
    duck_percent: i32,
    pending: Request,
    /// `duck_percent` changed during an episode.
    reapply: bool,
    /// An app captures from the virtual mic.
    capturing: bool,
    /// `duck_percent` of the last volume set.
    percent: i32,
    active: bool,
    start: f32,
    /// Last level applied in this episode.
    level: u8,
    /// Last volume set in this episode.
    set: Option<f32>,
    /// When the quiet wait ends (milliseconds on the caller's clock).
    quiet_end: Option<u64>,
}

impl DuckerMachine {
    /// `capturing`: an app already captures from the virtual mic.
    pub fn new(capturing: bool) -> Self {
        Self {
            address: None,
            duck_percent: wair_core::settings::DEFAULT_DUCK_PERCENT,
            pending: Request::None,
            reapply: false,
            capturing,
            percent: 0,
            active: false,
            start: 0.0,
            level: 0,
            set: None,
            quiet_end: None,
        }
    }

    /// A ducking episode is running.
    pub fn active(&self) -> bool { self.active }

    pub fn attached(&mut self, address: u64, settings: &HostSettings) {
        self.address = Some(address);
        self.duck_percent = settings.duck_percent;
    }

    pub fn detached(&mut self, address: u64) {
        if self.address == Some(address) {
            self.address = None;
        }
        self.post(Request::Restore);
    }

    /// The attached session changed.
    pub fn changed(&mut self, change: Change, report: ConversationReport) {
        if self.address.is_none() {
            return;
        }
        if change.contains(Change::CONVERSATION_LEVEL) {
            log::info!("ducker: conversation level {:?}", report.level);
            self.post(match report.level {
                Some(l @ 1..=LAST_STEP_LEVEL) => Request::Level(l),
                Some(8 | 9) => Request::Restore,
                _ => Request::None,
            });
        }
        if change.contains(Change::SETTINGS) && self.active && report.awareness == Some(false) {
            log::info!("ducker: conversation awareness turned off");
            self.post(Request::Restore);
        }
    }

    /// A pair's host settings changed. Kept apart from the pending request so it never replaces a
    /// level; a pending level reads the new percent anyway.
    pub fn host_settings_changed(&mut self, address: u64, settings: &HostSettings) {
        if self.address != Some(address) {
            return;
        }
        self.duck_percent = settings.duck_percent;
        if self.active && settings.duck_percent != self.percent {
            log::info!("ducker: lower to -> {} %", settings.duck_percent);
            self.reapply = true;
        }
    }

    /// An app started or stopped capturing from the virtual mic.
    pub fn capture_changed(&mut self, capturing: bool) {
        self.capturing = capturing;
        log::info!("ducker: mic capture {}", if capturing { "started" } else { "stopped" });
        if capturing {
            self.post(Request::Restore);
        }
    }

    /// Ends a due quiet wait. Only when nothing is pending: a pending level means the conversation
    /// went on, a pending restore covers it.
    pub fn tick(&mut self, now_ms: u64) {
        if self.quiet_end.is_some_and(|end| now_ms >= end) {
            self.quiet_end = None;
            if self.pending == Request::None {
                self.pending = Request::Quiet;
            }
        }
    }

    /// When [`DuckerMachine::tick`] is next due.
    pub fn deadline(&self) -> Option<u64> { self.quiet_end }

    /// Asks for a restore (on exit).
    pub fn request_restore(&mut self) { self.post(Request::Restore); }

    fn post(&mut self, request: Request) {
        if request != Request::None {
            self.pending = request;
        }
    }

    /// Acts on the pending request and a pending reapply.
    pub fn run(&mut self, volume: &mut dyn EndpointVolume, now_ms: u64) {
        let request = std::mem::replace(&mut self.pending, Request::None);
        let reapply = std::mem::take(&mut self.reapply);
        match request {
            Request::Restore => self.restore(volume),
            // Reads the current percent, so it covers a reapply.
            Request::Level(level) => self.apply(level, volume, now_ms),
            Request::None | Request::Quiet => {
                // A 1/2 applied after the timer fired cancels the quiet restore.
                if request == Request::Quiet && self.active && self.level > LOWEST_LEVEL {
                    log::info!("ducker: no level for {QUIET_MS} ms after level {}", self.level);
                    self.restore(volume);
                }
                if reapply {
                    self.reapply(volume);
                }
            }
        }
    }

    fn restore(&mut self, volume: &mut dyn EndpointVolume) {
        if !self.active {
            return;
        }
        if self.is_still_ours(volume) {
            self.set_volume(volume, self.start);
            log::info!("ducker: restore to {:.2}", self.start);
        } else {
            log::info!("ducker: restore skipped: volume changed by the user while ducked");
        }
        self.end_episode(volume);
    }

    /// Level 1/2 starts an episode (saves the start volume, keeps the endpoint until the restore);
    /// 3..7 only step a running episode and arm the quiet wait, 1/2 disarm it. Nothing starts
    /// while an app captures from the mic.
    fn apply(&mut self, level: u8, volume: &mut dyn EndpointVolume, now_ms: u64) {
        // Detached: a restore is pending.
        if self.address.is_none() {
            return;
        }
        if self.capturing {
            log::info!("ducker: level {level} ignored: mic in use");
            self.restore(volume);
            return;
        }
        if !self.active {
            if level > LOWEST_LEVEL {
                return;
            }
            if !volume.open() {
                log::warn!("ducker: duck skipped: default render endpoint not available");
                return;
            }
            let Some(start) = volume.get() else {
                log::warn!("ducker: duck skipped: volume not readable");
                self.end_episode(volume);
                return;
            };
            self.start = start;
            self.active = true;
            log::info!("ducker: episode start: volume {start:.2}");
        } else if !self.is_still_ours(volume) {
            log::info!("ducker: level {level}: volume changed by the user while ducked, kept; episode ended");
            self.end_episode(volume);
            return;
        }
        self.level = level;
        self.quiet_end = (level > LOWEST_LEVEL).then_some(now_ms + QUIET_MS);
        self.set_level_volume(volume, &format!("level {level}"));
    }

    /// The percent moved during an episode: the current level again with the new percent. Never
    /// starts an episode and leaves the quiet wait alone (no new level arrived).
    fn reapply(&mut self, volume: &mut dyn EndpointVolume) {
        if !self.active || self.address.is_none() {
            return;
        }
        if !self.is_still_ours(volume) {
            log::info!("ducker: lower to changed: volume changed by the user while ducked, kept; episode ended");
            self.end_episode(volume);
            return;
        }
        self.set_level_volume(volume, &format!("lower to changed, level {}", self.level));
    }

    /// The ducked volume is start x percent / 100, with the percent read on every change.
    fn set_level_volume(&mut self, volume: &mut dyn EndpointVolume, reason: &str) {
        let percent = self.duck_percent;
        let ducked = self.start * percent as f32 / 100.0;
        let level = ducked + (self.start - ducked) * RECOVERY[usize::from(self.level)];
        self.percent = percent;
        self.set_volume(volume, level);
        log::info!("ducker: {reason}: lower to {percent} % = {ducked:.2}, volume {level:.2} (start {:.2})", self.start);
    }

    fn is_still_ours(&self, volume: &mut dyn EndpointVolume) -> bool {
        self.set.is_some_and(|set| volume.get().is_some_and(|current| (current - set).abs() <= SAME_VOLUME_TOLERANCE))
    }

    fn end_episode(&mut self, volume: &mut dyn EndpointVolume) {
        self.quiet_end = None;
        volume.close();
        self.set = None;
        self.active = false;
    }

    fn set_volume(&mut self, volume: &mut dyn EndpointVolume, level: f32) {
        if volume.set(level) {
            self.set = Some(level);
        }
    }
}

enum Input {
    Attached(u64, HostSettings),
    Detached(u64),
    Changed(Change, ConversationReport),
    HostSettings(u64, HostSettings),
    Capture(bool),
    /// Restore and stop.
    Stop,
}

/// Runs a [`DuckerMachine`] on its own thread (session events may come on threads that must not
/// block). Dropping it restores the volume synchronously.
pub struct ConversationDucker {
    tx: Sender<Input>,
    worker: Option<JoinHandle<()>>,
}

impl ConversationDucker {
    /// `capturing`: an app already captures from the virtual mic.
    pub fn start(volume: impl EndpointVolume + 'static, capturing: bool) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("ducker".into())
            .spawn(move || worker(rx, DuckerMachine::new(capturing), volume))
            .expect("ducker thread");
        Self { tx, worker: Some(worker) }
    }

    /// The default console render endpoint's volume.
    #[cfg(windows)]
    pub fn start_windows(capturing: bool) -> Self { Self::start(DefaultEndpointVolume::default(), capturing) }

    pub fn attached(&self, address: u64, settings: &HostSettings) { self.send(Input::Attached(address, settings.clone())); }

    pub fn detached(&self, address: u64) { self.send(Input::Detached(address)); }

    /// An event of the attached session.
    pub fn changed(&self, change: Change, state: &DeviceState) {
        if change.contains(Change::CONVERSATION_LEVEL) || change.contains(Change::SETTINGS) {
            self.send(Input::Changed(change, state.into()));
        }
    }

    pub fn host_settings_changed(&self, address: u64, settings: &HostSettings) {
        self.send(Input::HostSettings(address, settings.clone()));
    }

    /// An app started or stopped capturing from the virtual mic.
    pub fn capture_changed(&self, capturing: bool) { self.send(Input::Capture(capturing)); }

    fn send(&self, input: Input) { let _ = self.tx.send(input); }
}

impl Drop for ConversationDucker {
    fn drop(&mut self) {
        self.send(Input::Stop);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn worker(rx: Receiver<Input>, mut m: DuckerMachine, mut volume: impl EndpointVolume) {
    let epoch = Instant::now();
    let now = || epoch.elapsed().as_millis() as u64;
    loop {
        let first = match m.deadline() {
            Some(end) => rx.recv_timeout(std::time::Duration::from_millis(end.saturating_sub(now()))),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut stop = false;
        let mut take = |m: &mut DuckerMachine, input: Input| match input {
            Input::Attached(a, s) => m.attached(a, &s),
            Input::Detached(a) => m.detached(a),
            Input::Changed(c, r) => m.changed(c, r),
            Input::HostSettings(a, s) => m.host_settings_changed(a, &s),
            Input::Capture(c) => m.capture_changed(c),
            Input::Stop => stop = true,
        };
        match first {
            Ok(input) => take(&mut m, input),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => take(&mut m, Input::Stop),
        }
        while let Ok(input) = rx.try_recv() {
            take(&mut m, input);
        }
        if stop {
            m.request_restore();
            m.run(&mut volume, now());
            return;
        }
        m.tick(now());
        m.run(&mut volume, now());
    }
}

/// The default console render endpoint's `IAudioEndpointVolume`.
#[cfg(windows)]
#[derive(Default)]
pub struct DefaultEndpointVolume {
    enumerator: Option<windows::Win32::Media::Audio::IMMDeviceEnumerator>,
    volume: Option<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume>,
}

// SAFETY: MMDevice objects are free-threaded (both-threaded); this is used by one thread at a time.
#[cfg(windows)]
unsafe impl Send for DefaultEndpointVolume {}

#[cfg(windows)]
impl EndpointVolume for DefaultEndpointVolume {
    fn open(&mut self) -> bool {
        use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender};
        use windows::Win32::System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance};
        if crate::mixer::ensure_mta().is_err() {
            return false;
        }
        if self.enumerator.is_none() {
            // SAFETY: a plain activation.
            match unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER) } {
                Ok(e) => self.enumerator = Some(e),
                Err(_) => return false,
            }
        }
        let Some(enumerator) = &self.enumerator else { return false };
        // SAFETY: COM calls on live objects.
        let volume = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole).and_then(|d| d.Activate(CLSCTX_ALL, None)) };
        self.volume = volume.ok();
        self.volume.is_some()
    }

    fn get(&mut self) -> Option<f32> {
        // SAFETY: COM call on a live object.
        self.volume.as_ref().and_then(|v| unsafe { v.GetMasterVolumeLevelScalar() }.ok())
    }

    fn set(&mut self, level: f32) -> bool {
        // SAFETY: COM call on a live object.
        self.volume.as_ref().is_some_and(|v| unsafe { v.SetMasterVolumeLevelScalar(level, std::ptr::null()) }.is_ok())
    }

    fn close(&mut self) { self.volume = None; }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake endpoint; `user` changes the volume behind the ducker's back.
    #[derive(Default)]
    struct FakeVolume {
        level: f32,
        open: bool,
        unavailable: bool,
        opens: u32,
        sets: Vec<f32>,
    }

    impl FakeVolume {
        fn at(level: f32) -> Self { Self { level, ..Self::default() } }
    }

    impl EndpointVolume for FakeVolume {
        fn open(&mut self) -> bool {
            self.opens += 1;
            self.open = !self.unavailable;
            self.open
        }
        fn get(&mut self) -> Option<f32> { self.open.then_some(self.level) }
        fn set(&mut self, level: f32) -> bool {
            assert!(self.open);
            self.level = level;
            self.sets.push(level);
            true
        }
        fn close(&mut self) { self.open = false; }
    }

    const A: u64 = 0x0011_2233_4455;

    fn host(percent: i32) -> HostSettings { HostSettings { duck_percent: percent, ..HostSettings::default() } }

    fn level(m: &mut DuckerMachine, v: &mut FakeVolume, l: u8, now: u64) {
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(l), awareness: Some(true) });
        m.run(v, now);
    }

    fn close(a: f32, b: f32) -> bool { (a - b).abs() < 1e-5 }

    fn attached(percent: i32) -> DuckerMachine {
        let mut m = DuckerMachine::new(false);
        m.attached(A, &host(percent));
        m
    }

    #[test]
    fn level_1_ducks_to_the_percent_of_the_start_volume_and_8_restores() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        assert!(m.active());
        assert!(close(v.level, 0.2));
        assert_eq!(m.deadline(), None);
        level(&mut m, &mut v, 8, 100);
        assert!(!m.active());
        assert!(close(v.level, 0.5));
        assert!(!v.open);
    }

    #[test]
    fn steps_rise_by_sixths_toward_the_start_volume() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.8);
        level(&mut m, &mut v, 2, 0);
        let ducked = 0.8 * 0.4;
        assert!(close(v.level, ducked));
        for l in 3..=7u8 {
            level(&mut m, &mut v, l, 10 * u64::from(l));
            let expected = ducked + (0.8 - ducked) * f32::from(l - 2) / 6.0;
            assert!(close(v.level, expected), "level {l}: {} vs {expected}", v.level);
        }
        level(&mut m, &mut v, 9, 100);
        assert!(close(v.level, 0.8));
    }

    #[test]
    fn only_level_1_or_2_starts_an_episode() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        for l in 3..=7 {
            level(&mut m, &mut v, l, 0);
        }
        level(&mut m, &mut v, 8, 0);
        assert!(!m.active());
        assert_eq!(v.opens, 0);
        assert!(v.sets.is_empty());
    }

    #[test]
    fn two_quiet_seconds_after_a_step_restore() {
        let mut m = attached(50);
        let mut v = FakeVolume::at(0.6);
        level(&mut m, &mut v, 1, 0);
        level(&mut m, &mut v, 4, 1000);
        assert_eq!(m.deadline(), Some(1000 + QUIET_MS));
        m.tick(2999);
        m.run(&mut v, 2999);
        assert!(m.active());
        m.tick(3000);
        m.run(&mut v, 3000);
        assert!(!m.active());
        assert!(close(v.level, 0.6));
    }

    #[test]
    fn a_new_low_level_cancels_the_quiet_wait() {
        let mut m = attached(50);
        let mut v = FakeVolume::at(0.6);
        level(&mut m, &mut v, 1, 0);
        level(&mut m, &mut v, 5, 100);
        level(&mut m, &mut v, 2, 500);
        assert_eq!(m.deadline(), None);
        m.tick(10_000);
        m.run(&mut v, 10_000);
        assert!(m.active());
        assert!(close(v.level, 0.3));
    }

    #[test]
    fn the_quiet_wait_yields_to_a_pending_request() {
        let mut m = attached(50);
        let mut v = FakeVolume::at(0.6);
        level(&mut m, &mut v, 1, 0);
        level(&mut m, &mut v, 3, 0);
        // A level arrived just before the wait ended: it wins, and arms a new wait.
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(6), awareness: Some(true) });
        m.tick(QUIET_MS);
        m.run(&mut v, QUIET_MS);
        assert!(m.active());
        assert_eq!(m.deadline(), Some(2 * QUIET_MS));
    }

    #[test]
    fn a_volume_changed_by_the_user_is_kept_and_ends_the_episode() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        v.level = 0.9;
        level(&mut m, &mut v, 4, 10);
        assert!(!m.active());
        assert_eq!(v.level, 0.9);
        // Also on the restore.
        level(&mut m, &mut v, 1, 20);
        v.level = 0.1;
        level(&mut m, &mut v, 8, 30);
        assert!(!m.active());
        assert_eq!(v.level, 0.1);
    }

    #[test]
    fn a_volume_within_the_tolerance_is_still_ours() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        v.level += 0.004;
        level(&mut m, &mut v, 8, 10);
        assert!(close(v.level, 0.5));
    }

    #[test]
    fn moving_the_percent_during_an_episode_reapplies_the_level() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        m.host_settings_changed(A, &host(60));
        m.run(&mut v, 10);
        assert!(close(v.level, 0.3));
        assert!(m.active());
        // Another pair's settings, or the same percent: nothing.
        m.host_settings_changed(0x1, &host(10));
        m.host_settings_changed(A, &host(60));
        m.run(&mut v, 20);
        assert_eq!(v.sets.len(), 2);
    }

    #[test]
    fn a_percent_change_outside_an_episode_is_used_by_the_next_one() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(1.0);
        m.host_settings_changed(A, &host(20));
        m.run(&mut v, 0);
        assert!(v.sets.is_empty());
        level(&mut m, &mut v, 1, 10);
        assert!(close(v.level, 0.2));
    }

    #[test]
    fn mic_capture_blocks_and_ends_episodes() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        m.capture_changed(true);
        m.run(&mut v, 10);
        assert!(!m.active());
        assert!(close(v.level, 0.5));
        level(&mut m, &mut v, 1, 20);
        assert!(!m.active());
        m.capture_changed(false);
        m.run(&mut v, 30);
        level(&mut m, &mut v, 2, 40);
        assert!(m.active());
        let mut m = DuckerMachine::new(true);
        m.attached(A, &host(40));
        level(&mut m, &mut v, 1, 0);
        assert_eq!(v.opens, 2);
    }

    #[test]
    fn awareness_off_and_detach_restore() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        level(&mut m, &mut v, 1, 0);
        m.changed(Change::SETTINGS, ConversationReport { level: Some(1), awareness: Some(false) });
        m.run(&mut v, 10);
        assert!(!m.active());
        assert!(close(v.level, 0.5));
        level(&mut m, &mut v, 1, 20);
        m.detached(A);
        m.run(&mut v, 30);
        assert!(!m.active());
        assert!(close(v.level, 0.5));
        // Detached: levels are ignored.
        level(&mut m, &mut v, 1, 40);
        assert!(!m.active());
    }

    #[test]
    fn an_unavailable_endpoint_skips_the_episode() {
        let mut m = attached(40);
        let mut v = FakeVolume { unavailable: true, ..FakeVolume::at(0.5) };
        level(&mut m, &mut v, 1, 0);
        assert!(!m.active());
        assert!(v.sets.is_empty());
    }

    #[test]
    fn the_latest_request_wins() {
        let mut m = attached(40);
        let mut v = FakeVolume::at(0.5);
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(1), awareness: None });
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(8), awareness: None });
        m.run(&mut v, 0);
        assert!(!m.active());
        assert_eq!(v.opens, 0);
        // Unknown levels post nothing.
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(1), awareness: None });
        m.changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(0), awareness: None });
        m.run(&mut v, 0);
        assert!(m.active());
    }

    #[test]
    fn dropping_the_threaded_ducker_restores() {
        use std::sync::{Arc, Mutex};
        struct Shared(Arc<Mutex<FakeVolume>>);
        impl EndpointVolume for Shared {
            fn open(&mut self) -> bool { self.0.lock().unwrap().open() }
            fn get(&mut self) -> Option<f32> { self.0.lock().unwrap().get() }
            fn set(&mut self, level: f32) -> bool { self.0.lock().unwrap().set(level) }
            fn close(&mut self) { self.0.lock().unwrap().close() }
        }
        let v = Arc::new(Mutex::new(FakeVolume::at(0.5)));
        let d = ConversationDucker::start(Shared(v.clone()), false);
        d.attached(A, &host(40));
        d.send(Input::Changed(Change::CONVERSATION_LEVEL, ConversationReport { level: Some(1), awareness: Some(true) }));
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while v.lock().unwrap().sets.is_empty() && Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(close(v.lock().unwrap().level, 0.2));
        drop(d);
        assert!(close(v.lock().unwrap().level, 0.5));
    }
}
