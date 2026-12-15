//! Ear pause (`EarPause.cs`): pauses every playing media session when a bud leaves the ear, and
//! resumes what it paused when a bud is back within [`RESUME_WINDOW_MS`] of both leaving.
//!
//! It acts only while the pair's ear detection is on and the pair is Windows' default output. It
//! never plays anything it did not pause, and forgets what it paused (no resume) when the session
//! changes, the pair detaches, ear detection is turned off, or no bud is back within the window.
//!
//! [`EarPauseMachine`] holds the rules, fed with events and a millisecond clock; Windows' media
//! sessions (GSMTC) are behind [`MediaControl`]. [`EarPause`] runs the machine on its own thread,
//! since each media call may wait up to 3 s.

use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wair_core::device::{Change, DeviceState, EarStatus};

/// Both buds out: a bud back within this long resumes.
pub const RESUME_WINDOW_MS: u64 = 15_000;
const UNKNOWN: i32 = -1;

/// Windows' media sessions, as ear pause uses them.
pub trait MediaControl: Send {
    /// Pauses every playing session and remembers them (earlier ones stay remembered); while any
    /// are remembered, playback started by the user or another app forgets them. The number
    /// paused (0 = nothing was playing); an error only when nothing was paused because of it.
    fn pause_all(&mut self) -> io::Result<u32>;
    /// If nothing plays, resumes the remembered sessions that are still paused; always forgets
    /// them. The number resumed; an error only when nothing was resumed because of it.
    fn resume_paused(&mut self) -> io::Result<u32>;
    /// Forgets the remembered sessions without resuming them.
    fn forget(&mut self);
    /// The pair is Windows' default output.
    fn is_default_output(&mut self, address: u64) -> io::Result<bool>;
}

/// What a session event says, taken from the pair's [`DeviceState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarReport {
    pub ear_detection: Option<bool>,
    pub primary: Option<EarStatus>,
    pub secondary: Option<EarStatus>,
}

impl EarReport {
    fn in_ear(&self) -> i32 { i32::from(self.primary == Some(EarStatus::InEar)) + i32::from(self.secondary == Some(EarStatus::InEar)) }
}

impl From<&DeviceState> for EarReport {
    fn from(s: &DeviceState) -> Self { Self { ear_detection: s.ear_detection(), primary: s.primary_ear, secondary: s.secondary_ear } }
}

/// The ear-pause rules. Event methods only record (the latest bud count wins);
/// [`EarPauseMachine::run`] acts on the media sessions.
pub struct EarPauseMachine {
    /// The attached pair.
    address: Option<u64>,
    /// Buds in ear, as last reported; [`UNKNOWN`] until the first report.
    latest: i32,
    /// The pair's ear detection, as last reported.
    ear_detection: Option<bool>,
    ear_detection_on: bool,
    reset: bool,
    forget: Option<String>,
    /// When the resume window ends (milliseconds on the caller's clock).
    window_end: Option<u64>,
    /// The count last acted on.
    applied: i32,
    /// Sessions paused here are remembered (a pause paused at least one since the last resume or forget).
    pending: bool,
}

impl Default for EarPauseMachine {
    fn default() -> Self { Self::new() }
}

impl EarPauseMachine {
    pub fn new() -> Self {
        Self {
            address: None,
            latest: UNKNOWN,
            ear_detection: None,
            ear_detection_on: false,
            reset: false,
            forget: None,
            window_end: None,
            applied: UNKNOWN,
            pending: false,
        }
    }

    pub fn attached(&mut self, address: u64, report: EarReport) {
        self.address = Some(address);
        self.latest = UNKNOWN;
        self.ear_detection = report.ear_detection;
        self.ear_detection_on = report.ear_detection == Some(true);
        self.reset = true;
        self.forget = Some("session changed".into());
    }

    pub fn detached(&mut self, address: u64) {
        if self.address == Some(address) {
            self.address = None;
            self.latest = UNKNOWN;
            self.reset = true;
            self.forget = Some("AirPods detached".into());
        }
    }

    /// The attached session changed.
    pub fn changed(&mut self, change: Change, report: EarReport) {
        if change.0 & (Change::EAR.0 | Change::SETTINGS.0) == 0 || self.address.is_none() {
            return;
        }
        self.ear_detection = report.ear_detection;
        let on = report.ear_detection == Some(true);
        if self.ear_detection_on && !on {
            self.forget = Some("ear detection turned off".into());
        }
        self.ear_detection_on = on;
        if change.contains(Change::EAR) {
            self.latest = report.in_ear();
        }
    }

    /// Ends a due resume window: what was paused is forgotten.
    pub fn tick(&mut self, now_ms: u64) {
        if self.window_end.is_some_and(|end| now_ms >= end) {
            self.window_end = None;
            self.forget = Some(format!("no bud back in ear within {} s", RESUME_WINDOW_MS / 1000));
        }
    }

    /// When [`EarPauseMachine::tick`] is next due.
    pub fn deadline(&self) -> Option<u64> { self.window_end }

    /// Acts on everything recorded since the last run.
    pub fn run(&mut self, media: &mut dyn MediaControl, now_ms: u64) {
        loop {
            let reset = std::mem::take(&mut self.reset);
            let forget = self.forget.take();
            let address = self.address;
            let count = self.latest;
            if count > 0 {
                // A bud is in ear: the window is over either way.
                self.window_end = None;
            }
            if !reset && forget.is_none() && (address.is_none() || count == self.applied) {
                return;
            }
            if reset {
                self.applied = UNKNOWN;
            }
            if let Some(reason) = forget {
                self.forget_paused(&reason, media);
            }
            if let Some(address) = address
                && count != self.applied
            {
                self.apply(address, self.applied, count, media, now_ms);
                self.applied = count;
            }
        }
    }

    fn apply(&mut self, address: u64, previous: i32, count: i32, media: &mut dyn MediaControl, now_ms: u64) {
        let what = format!("in ear {} -> {count}", if previous == UNKNOWN { "?".to_string() } else { previous.to_string() });
        if previous == UNKNOWN {
            log::info!("earpause: {what}: first report, no action");
            return;
        }
        if count < previous {
            self.removed(address, &what, count, media, now_ms);
            return;
        }
        if !self.pending {
            log::info!("earpause: {what}: no resume (nothing paused by WPods)");
            return;
        }
        self.pending = false;
        if !self.can_act(address, &what, media) {
            media.forget();
            log::info!("earpause: {what}: resume skipped, paused sessions forgotten");
            return;
        }
        let resumed = match media.resume_paused() {
            Ok(n) if n > 0 => format!("{n} session(s) resumed"),
            Ok(_) => "nothing resumed (forgotten after other playback, something is playing, or no session still paused)".into(),
            Err(e) => format!("error {e}"),
        };
        log::info!("earpause: {what}: resume -> {resumed}");
    }

    /// Never plays: pauses whatever is playing, and at 0 in ear starts the resume window.
    fn removed(&mut self, address: u64, what: &str, count: i32, media: &mut dyn MediaControl, now_ms: u64) {
        if self.can_act(address, what, media) {
            let paused = media.pause_all();
            self.pending |= paused.as_ref().is_ok_and(|&n| n > 0);
            match paused {
                Ok(n) => log::info!("earpause: {what}: pause all -> {n} session(s) paused"),
                Err(e) => log::info!("earpause: {what}: pause all -> error {e}"),
            }
        }
        if count != 0 {
            return;
        }
        if !self.pending {
            log::info!("earpause: {what}: no bud in ear, nothing to resume");
            return;
        }
        self.window_end = Some(now_ms + RESUME_WINDOW_MS);
        log::info!("earpause: {what}: no bud in ear; resume if one is back within {} s", RESUME_WINDOW_MS / 1000);
    }

    fn forget_paused(&mut self, reason: &str, media: &mut dyn MediaControl) {
        self.window_end = None;
        if !self.pending {
            return;
        }
        self.pending = false;
        media.forget();
        log::info!("earpause: {reason}: paused sessions forgotten (no resume)");
    }

    fn can_act(&self, address: u64, what: &str, media: &mut dyn MediaControl) -> bool {
        if self.ear_detection != Some(true) {
            let state = if self.ear_detection.is_none() { "unknown" } else { "off" };
            log::info!("earpause: {what}: skipped, ear detection is {state}");
            return false;
        }
        match media.is_default_output(address) {
            Ok(true) => true,
            Ok(false) => {
                log::info!("earpause: {what}: skipped, AirPods are not the default output");
                false
            }
            Err(e) => {
                log::info!("earpause: {what}: skipped, AirPods are not the default output ({e})");
                false
            }
        }
    }
}

enum Input {
    Attached(u64, EarReport),
    Detached(u64),
    Changed(Change, EarReport),
    Stop,
}

/// Runs an [`EarPauseMachine`] on its own thread. Feed it the session events.
pub struct EarPause {
    tx: Sender<Input>,
    worker: Option<JoinHandle<()>>,
}

impl EarPause {
    pub fn start(media: impl MediaControl + 'static) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new().name("earpause".into()).spawn(move || worker(rx, media)).expect("ear pause thread");
        Self { tx, worker: Some(worker) }
    }

    /// Windows' media sessions; `is_default_output` tells whether a pair is Windows' default
    /// output (the app's `wair_win::audio::is_default_output`).
    #[cfg(windows)]
    pub fn start_windows(is_default_output: impl FnMut(u64) -> io::Result<bool> + Send + 'static) -> Self {
        Self::start(GsmtcMedia::new(is_default_output))
    }

    pub fn attached(&self, address: u64, state: &DeviceState) { let _ = self.tx.send(Input::Attached(address, state.into())); }

    pub fn detached(&self, address: u64) { let _ = self.tx.send(Input::Detached(address)); }

    /// An event of the attached session.
    pub fn changed(&self, change: Change, state: &DeviceState) {
        if change.0 & (Change::EAR.0 | Change::SETTINGS.0) != 0 {
            let _ = self.tx.send(Input::Changed(change, state.into()));
        }
    }
}

impl Drop for EarPause {
    fn drop(&mut self) {
        let _ = self.tx.send(Input::Stop);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

fn worker(rx: Receiver<Input>, mut media: impl MediaControl) {
    let mut m = EarPauseMachine::new();
    let epoch = Instant::now();
    let now = || epoch.elapsed().as_millis() as u64;
    loop {
        let first = match m.deadline() {
            Some(end) => rx.recv_timeout(Duration::from_millis(end.saturating_sub(now()))),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let mut inputs = Vec::new();
        match first {
            Ok(input) => inputs.push(input),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        inputs.extend(rx.try_iter());
        for input in inputs {
            match input {
                Input::Attached(a, r) => m.attached(a, r),
                Input::Detached(a) => m.detached(a),
                Input::Changed(c, r) => m.changed(c, r),
                Input::Stop => return,
            }
        }
        m.tick(now());
        m.run(&mut media, now());
    }
}

#[cfg(windows)]
pub use gsmtc::GsmtcMedia;

/// The helper DLL's `wpn_media_*` functions over GlobalSystemMediaTransportControls. Each WinRT
/// call waits at most 3 s. While sessions are remembered, `SessionsChanged` and every session's
/// `PlaybackInfoChanged` are watched: when the number of playing sessions rises above the fewest
/// seen since the pause (the user played a remembered session, or any app started playback), the
/// remembered sessions are forgotten.
#[cfg(windows)]
mod gsmtc {
    use std::io;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, MutexGuard, Weak};
    use std::time::Duration;

    use windows::Foundation::TypedEventHandler;
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    };
    use windows::Win32::Foundation::{E_FAIL, ERROR_TIMEOUT};
    use windows::core::{Error, HRESULT, Result};

    use super::MediaControl;

    const MEDIA_TIMEOUT: Duration = Duration::from_secs(3);

    /// Waits for a WinRT async operation for at most [`MEDIA_TIMEOUT`]; cancels it on timeout.
    macro_rules! wait_result {
        ($op:expr) => {{
            let op = $op;
            let (tx, rx) = mpsc::channel();
            op.when(move |r| {
                let _ = tx.send(r);
            })?;
            match rx.recv_timeout(MEDIA_TIMEOUT) {
                Ok(r) => r,
                Err(_) => {
                    let _ = op.Cancel();
                    Err(Error::from(HRESULT::from_win32(ERROR_TIMEOUT.0)))
                }
            }
        }};
    }

    struct Subscription {
        session: Session,
        token: i64,
    }

    struct Watch {
        manager: Manager,
        sessions_changed: i64,
        sessions: Vec<Subscription>,
    }

    #[derive(Default)]
    struct State {
        /// SourceAppUserModelIds of the sessions paused here.
        paused_apps: Vec<String>,
        watch: Option<Watch>,
        /// Handlers of an older watch see a different value and do nothing.
        generation: u32,
        /// Fewest playing sessions seen since the last pause; more = someone played.
        fewest_playing: i32,
        /// An event arrived since the evaluator last read the sessions.
        dirty: bool,
        /// SessionsChanged arrived: subscribe the new session list.
        resubscribe: bool,
        /// An event thread runs `evaluate`.
        evaluating: bool,
    }

    struct Shared {
        /// Never held across a WinRT call.
        state: Mutex<State>,
    }

    impl Shared {
        fn lock(&self) -> MutexGuard<'_, State> { self.state.lock().unwrap_or_else(|e| e.into_inner()) }

        /// Forgets the remembered sessions and detaches the watch (release it after unlocking).
        fn take_watch(state: &mut State) -> Option<Watch> {
            state.paused_apps.clear();
            state.generation = state.generation.wrapping_add(1);
            state.dirty = false;
            state.resubscribe = false;
            state.watch.take()
        }
    }

    /// Windows' media sessions; `is_default_output` answers [`MediaControl::is_default_output`].
    pub struct GsmtcMedia {
        shared: Arc<Shared>,
        is_default_output: Box<dyn FnMut(u64) -> io::Result<bool> + Send>,
    }

    impl GsmtcMedia {
        pub fn new(is_default_output: impl FnMut(u64) -> io::Result<bool> + Send + 'static) -> Self {
            Self { shared: Arc::new(Shared { state: Mutex::default() }), is_default_output: Box::new(is_default_output) }
        }
    }

    impl Drop for GsmtcMedia {
        fn drop(&mut self) { self.forget(); }
    }

    fn other(e: Error) -> io::Error { io::Error::other(e) }

    fn media_manager() -> Result<Manager> {
        crate::mixer::ensure_mta()?;
        wait_result!(Manager::RequestAsync()?)
    }

    fn is_playing(session: &Session) -> Result<bool> { Ok(session.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing) }

    /// Sessions that cannot be read (closing) count as not playing.
    fn count_playing(sessions: &[Session]) -> i32 { sessions.iter().map(|s| i32::from(is_playing(s).unwrap_or(false))).sum() }

    fn sessions(manager: &Manager) -> Result<Vec<Session>> {
        let list = manager.GetSessions()?;
        (0..list.Size()?).map(|i| list.GetAt(i)).collect()
    }

    fn revoke(subscriptions: Vec<Subscription>) {
        for s in subscriptions {
            // The session may be gone already.
            let _ = s.session.RemovePlaybackInfoChanged(s.token);
        }
    }

    fn release(watch: Option<Watch>) {
        let Some(watch) = watch else { return };
        let _ = watch.manager.RemoveSessionsChanged(watch.sessions_changed);
        revoke(watch.sessions);
    }

    fn subscribe(sessions: &[Session], generation: u32, shared: &Weak<Shared>) -> Vec<Subscription> {
        sessions
            .iter()
            .filter_map(|session| {
                let weak = shared.clone();
                // A closing session is not watched, as in `count_playing`.
                let token = session
                    .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                        on_event(&weak, generation, false);
                        Ok(())
                    }))
                    .ok()?;
                Some(Subscription { session: session.clone(), token })
            })
            .collect()
    }

    fn on_event(shared: &Weak<Shared>, generation: u32, sessions_changed: bool) {
        let Some(shared) = shared.upgrade() else { return };
        let start = {
            let mut s = shared.lock();
            let current = s.watch.is_some() && s.generation == generation && !s.paused_apps.is_empty();
            if current {
                s.dirty = true;
                s.resubscribe |= sessions_changed;
            }
            let start = current && !s.evaluating;
            if start {
                s.evaluating = true;
            }
            start
        };
        if start {
            evaluate(&shared);
        }
    }

    /// One event thread at a time: re-reads the sessions after every event (a later event repeats
    /// the loop, so reads are in order). A rise of the playing count above the fewest seen since
    /// the pause forgets the remembered sessions (the watch stays until the next call replaces or
    /// releases it).
    fn evaluate(shared: &Arc<Shared>) {
        loop {
            let (resubscribe, generation, manager) = {
                let mut s = shared.lock();
                if s.watch.is_none() || !s.dirty || s.paused_apps.is_empty() {
                    s.evaluating = false;
                    return;
                }
                s.dirty = false;
                let resubscribe = std::mem::take(&mut s.resubscribe);
                (resubscribe, s.generation, s.watch.as_ref().map(|w| w.manager.clone()).expect("watch"))
            };
            let mut subscriptions = None;
            let mut playing = -1;
            // Unreadable now: the next event reads again.
            if let Ok(list) = sessions(&manager) {
                if resubscribe {
                    subscriptions = Some(subscribe(&list, generation, &Arc::downgrade(shared)));
                }
                playing = count_playing(&list);
            }
            let replaced = {
                let mut s = shared.lock();
                let mut replaced = Vec::new();
                if s.watch.is_some() && s.generation == generation {
                    match subscriptions {
                        Some(new) => replaced = std::mem::replace(&mut s.watch.as_mut().expect("watch").sessions, new),
                        // Reading failed: the next event subscribes again.
                        None if resubscribe => s.resubscribe = true,
                        None => {}
                    }
                    if playing > s.fewest_playing {
                        s.paused_apps.clear();
                    } else if playing >= 0 {
                        s.fewest_playing = playing;
                    }
                } else if let Some(new) = subscriptions {
                    replaced = new;
                }
                replaced
            };
            revoke(replaced);
        }
    }

    impl GsmtcMedia {
        fn try_pause_all(&mut self) -> Result<std::result::Result<u32, Error>> {
            let manager = media_manager()?;
            let mut paused = Vec::new();
            let mut failure = None;
            for session in sessions(&manager)? {
                let r = (|| -> Result<Option<String>> {
                    if !is_playing(&session)? {
                        return Ok(None);
                    }
                    if !wait_result!(session.TryPauseAsync()?)? {
                        return Err(E_FAIL.into());
                    }
                    Ok(Some(session.SourceAppUserModelId()?.to_string()))
                })();
                match r {
                    Ok(Some(app)) => paused.push(app),
                    Ok(None) => {}
                    Err(e) => failure = Some(e),
                }
            }
            if !paused.is_empty() {
                // A fresh watch with a fresh baseline; its handlers stay inert until the generation
                // reaches theirs.
                let generation = self.shared.lock().generation.wrapping_add(1);
                let weak = Arc::downgrade(&self.shared);
                let mut watch = None;
                let mut playing = 0;
                let w = weak.clone();
                if let Ok(token) = manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
                    on_event(&w, generation, true);
                    Ok(())
                })) {
                    let mut new = Watch { manager: manager.clone(), sessions_changed: token, sessions: Vec::new() };
                    match sessions(&manager) {
                        Ok(list) => {
                            new.sessions = subscribe(&list, generation, &weak);
                            playing = count_playing(&list);
                            watch = Some(new);
                        }
                        // No watch: the paused sessions are still remembered for resume, only never
                        // forgotten early.
                        Err(_) => release(Some(new)),
                    }
                }
                let watching = watch.is_some();
                let replaced = {
                    let mut s = self.shared.lock();
                    let replaced = std::mem::replace(&mut s.watch, watch);
                    s.generation = generation;
                    s.paused_apps.extend(paused.iter().cloned());
                    s.fewest_playing = playing;
                    s.dirty = false;
                    s.resubscribe = false;
                    replaced
                };
                release(replaced);
                if watching {
                    // Replays an event dropped before the commit (e.g. a paused session leaving
                    // Playing after the baseline read).
                    on_event(&weak, generation, false);
                }
            }
            Ok(match failure {
                Some(e) if paused.is_empty() => Err(e),
                _ => Ok(paused.len() as u32),
            })
        }

        fn try_resume(apps: &mut Vec<String>) -> Result<u32> {
            let list = sessions(&media_manager()?)?;
            if count_playing(&list) != 0 {
                return Ok(0);
            }
            let mut resumed = 0;
            let mut failure = None;
            for session in list {
                let r = (|| -> Result<bool> {
                    if session.GetPlaybackInfo()?.PlaybackStatus()? != Status::Paused {
                        return Ok(false);
                    }
                    // Each remembered entry resumes at most one session of that app.
                    let app = session.SourceAppUserModelId()?.to_string();
                    let Some(i) = apps.iter().position(|a| *a == app) else { return Ok(false) };
                    apps.remove(i);
                    if !wait_result!(session.TryPlayAsync()?)? {
                        return Err(E_FAIL.into());
                    }
                    Ok(true)
                })();
                match r {
                    Ok(true) => resumed += 1,
                    Ok(false) => {}
                    Err(e) => failure = Some(e),
                }
            }
            match failure {
                Some(e) if resumed == 0 => Err(e),
                _ => Ok(resumed),
            }
        }
    }

    impl MediaControl for GsmtcMedia {
        fn pause_all(&mut self) -> io::Result<u32> {
            match self.try_pause_all() {
                Ok(r) => r.map_err(other),
                Err(e) => Err(other(e)),
            }
        }

        fn resume_paused(&mut self) -> io::Result<u32> {
            let (mut apps, watch) = {
                let mut s = self.shared.lock();
                let apps = std::mem::take(&mut s.paused_apps);
                (apps, Shared::take_watch(&mut s))
            };
            release(watch);
            if apps.is_empty() {
                return Ok(0);
            }
            Self::try_resume(&mut apps).map_err(other)
        }

        fn forget(&mut self) {
            let watch = Shared::take_watch(&mut self.shared.lock());
            release(watch);
        }

        fn is_default_output(&mut self, address: u64) -> io::Result<bool> { (self.is_default_output)(address) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Live: lists the media sessions and their playback status. Never pauses or plays.
        #[test]
        #[ignore = "live: reads Windows' media sessions"]
        fn live_lists_media_sessions() {
            let manager = media_manager().expect("GSMTC manager");
            let list = sessions(&manager).expect("sessions");
            println!("{} media session(s), {} playing", list.len(), count_playing(&list));
            for s in &list {
                let app = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
                let status = s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).map(|st| st.0);
                println!("  {app}: status {status:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeMedia {
        default_output: bool,
        playing: u32,
        /// Sessions remembered by the fake.
        remembered: u32,
        calls: Vec<&'static str>,
    }

    impl MediaControl for FakeMedia {
        fn pause_all(&mut self) -> io::Result<u32> {
            self.calls.push("pause");
            let n = std::mem::take(&mut self.playing);
            self.remembered += n;
            Ok(n)
        }
        fn resume_paused(&mut self) -> io::Result<u32> {
            self.calls.push("resume");
            let n = std::mem::take(&mut self.remembered);
            self.playing += n;
            Ok(n)
        }
        fn forget(&mut self) {
            self.calls.push("forget");
            self.remembered = 0;
        }
        fn is_default_output(&mut self, _: u64) -> io::Result<bool> { Ok(self.default_output) }
    }

    const A: u64 = 0x0011_2233_4455;

    fn report(detection: Option<bool>, buds: i32) -> EarReport {
        let ear = |n| if buds >= n { Some(EarStatus::InEar) } else { Some(EarStatus::OutOfEar) };
        EarReport { ear_detection: detection, primary: ear(1), secondary: ear(2) }
    }

    fn setup() -> (EarPauseMachine, FakeMedia) {
        let mut m = EarPauseMachine::new();
        let mut media = FakeMedia { default_output: true, playing: 1, ..FakeMedia::default() };
        m.attached(A, report(Some(true), 2));
        m.run(&mut media, 0);
        ears(&mut m, &mut media, 2, 0);
        (m, media)
    }

    fn ears(m: &mut EarPauseMachine, media: &mut FakeMedia, buds: i32, now: u64) {
        m.changed(Change::EAR, report(Some(true), buds));
        m.tick(now);
        m.run(media, now);
    }

    #[test]
    fn the_first_report_after_attaching_does_nothing() {
        let mut m = EarPauseMachine::new();
        let mut media = FakeMedia { default_output: true, playing: 1, ..FakeMedia::default() };
        m.attached(A, report(Some(true), 0));
        m.run(&mut media, 0);
        ears(&mut m, &mut media, 0, 0);
        assert!(media.calls.is_empty());
        assert_eq!(media.playing, 1);
    }

    #[test]
    fn a_bud_out_pauses_and_back_resumes() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 1, 100);
        assert_eq!(media.calls, ["pause"]);
        assert_eq!(m.deadline(), None, "one bud still in: no window");
        ears(&mut m, &mut media, 2, 5000);
        assert_eq!(media.calls, ["pause", "resume"]);
        assert_eq!(media.playing, 1);
    }

    #[test]
    fn both_out_resume_only_within_the_window() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 0, 1000);
        assert_eq!(m.deadline(), Some(1000 + RESUME_WINDOW_MS));
        ears(&mut m, &mut media, 1, 1000 + RESUME_WINDOW_MS - 1);
        assert_eq!(media.calls, ["pause", "resume"]);
        assert_eq!(m.deadline(), None);

        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 0, 1000);
        m.tick(1000 + RESUME_WINDOW_MS);
        m.run(&mut media, 1000 + RESUME_WINDOW_MS);
        assert_eq!(media.calls, ["pause", "forget"]);
        ears(&mut m, &mut media, 2, 20_000);
        assert_eq!(media.calls, ["pause", "forget"], "nothing paused by us: no resume");
    }

    #[test]
    fn both_out_with_nothing_playing_starts_no_window() {
        let (mut m, mut media) = setup();
        media.playing = 0;
        ears(&mut m, &mut media, 0, 0);
        assert_eq!(media.calls, ["pause"]);
        assert_eq!(m.deadline(), None);
    }

    #[test]
    fn one_then_both_out_keeps_the_first_pause() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 1, 0);
        ears(&mut m, &mut media, 0, 10);
        assert_eq!(media.calls, ["pause", "pause"]);
        assert_eq!(m.deadline(), Some(10 + RESUME_WINDOW_MS));
        ears(&mut m, &mut media, 2, 100);
        assert_eq!(media.calls, ["pause", "pause", "resume"]);
    }

    #[test]
    fn not_the_default_output_or_detection_off_does_nothing() {
        let (mut m, mut media) = setup();
        media.default_output = false;
        ears(&mut m, &mut media, 1, 0);
        assert!(media.calls.is_empty());

        let (mut m, mut media) = setup();
        m.changed(Change::EAR, report(None, 1));
        m.run(&mut media, 0);
        assert!(media.calls.is_empty());
    }

    #[test]
    fn a_resume_that_can_no_longer_act_forgets() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 1, 0);
        media.default_output = false;
        ears(&mut m, &mut media, 2, 10);
        assert_eq!(media.calls, ["pause", "forget"]);
    }

    #[test]
    fn turning_ear_detection_off_forgets() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 1, 0);
        m.changed(Change::SETTINGS, report(Some(false), 1));
        m.run(&mut media, 10);
        assert_eq!(media.calls, ["pause", "forget"]);
    }

    #[test]
    fn detaching_or_a_new_session_forgets() {
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 0, 0);
        m.detached(A);
        m.run(&mut media, 10);
        assert_eq!(media.calls, ["pause", "forget"]);
        assert_eq!(m.deadline(), None);
        // Another pair's detach is ignored.
        let (mut m, mut media) = setup();
        ears(&mut m, &mut media, 1, 0);
        m.detached(0x1);
        m.run(&mut media, 10);
        assert_eq!(media.calls, ["pause"]);
        m.attached(A, report(Some(true), 2));
        m.run(&mut media, 20);
        assert_eq!(media.calls, ["pause", "forget"]);
        // After the re-attach the first report is new again.
        ears(&mut m, &mut media, 1, 30);
        assert_eq!(media.calls, ["pause", "forget"]);
    }

    #[test]
    fn rapid_changes_act_on_the_latest_count() {
        let (mut m, mut media) = setup();
        m.changed(Change::EAR, report(Some(true), 1));
        m.changed(Change::EAR, report(Some(true), 2));
        m.run(&mut media, 0);
        assert!(media.calls.is_empty());
    }

    #[test]
    fn the_threaded_ear_pause_pauses() {
        use std::sync::{Arc, Mutex};
        struct Shared(Arc<Mutex<FakeMedia>>);
        impl MediaControl for Shared {
            fn pause_all(&mut self) -> io::Result<u32> { self.0.lock().unwrap().pause_all() }
            fn resume_paused(&mut self) -> io::Result<u32> { self.0.lock().unwrap().resume_paused() }
            fn forget(&mut self) { self.0.lock().unwrap().forget() }
            fn is_default_output(&mut self, a: u64) -> io::Result<bool> { self.0.lock().unwrap().is_default_output(a) }
        }
        let media = Arc::new(Mutex::new(FakeMedia { default_output: true, playing: 2, ..FakeMedia::default() }));
        let e = EarPause::start(Shared(media.clone()));
        let _ = e.tx.send(Input::Attached(A, report(Some(true), 2)));
        let _ = e.tx.send(Input::Changed(Change::EAR, report(Some(true), 2)));
        // Events that arrive together count as their latest: let the first report land alone.
        thread::sleep(Duration::from_millis(200));
        let _ = e.tx.send(Input::Changed(Change::EAR, report(Some(true), 1)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while media.lock().unwrap().calls.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        drop(e);
        assert_eq!(media.lock().unwrap().calls, ["pause"]);
    }
}
