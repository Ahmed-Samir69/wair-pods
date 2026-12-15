//! One slot's stage (`MicPipeline.StageSlot`): created on its own thread (model loads take up to a
//! second) and swapped in by the mic thread at a frame boundary. [`SlotState`] lives under the
//! pipeline lock, [`Pending`] is handed from the creating thread to the mic thread, [`Active`] is
//! the mic thread's.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::thread;

use super::MicSlot;
use crate::models::catalog::MicOption;
use crate::stage::MicStage;

/// A stage to swap in: the option and its stage (none for Off or "raw").
pub(super) struct Swap {
    pub option: Option<&'static MicOption>,
    pub stage: Option<Box<dyn MicStage>>,
}

/// Set under the pipeline lock, taken by the mic thread.
#[derive(Default)]
pub(super) struct Pending(pub(super) Mutex<Option<Swap>>);

impl Pending {
    /// Returns the stage of a pending swap the mic thread never took, for the caller to dispose.
    pub fn publish(&self, swap: Swap) -> Option<Box<dyn MicStage>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).replace(swap).and_then(|s| s.stage)
    }

    pub fn clear(&self) -> Option<Box<dyn MicStage>> { self.0.lock().unwrap_or_else(|e| e.into_inner()).take().and_then(|s| s.stage) }

    /// Mic thread: never waits on the creating thread; a swap missed now is taken at the next frame.
    fn try_take(&self) -> Option<Swap> { self.0.try_lock().ok().and_then(|mut p| p.take()) }
}

/// Under the pipeline lock.
pub(super) struct SlotState {
    pub slot: MicSlot,
    pub requested: Option<&'static str>,
    pub published: Option<&'static str>,
    pub generation: u64,
}

/// What [`SlotState::request`] asks the pipeline to do.
pub(super) enum Request {
    /// Already requested.
    None,
    /// No stage to create (Off or "raw"): publish this swap now and report Ready.
    Publish(Swap),
    /// Create this option's stage on its own thread for this generation (reported Loading).
    Create(&'static MicOption, u64),
}

impl SlotState {
    pub fn new(slot: MicSlot) -> Self { Self { slot, requested: None, published: None, generation: 0 } }

    pub fn kind(&self) -> &'static str { kind(self.slot) }

    /// Starts creating the stage unless already requested; None = none, and "raw" has no stage.
    pub fn request(&mut self, option: Option<&'static MicOption>) -> Request {
        let id = option.map(|o| o.id);
        if id == self.requested {
            return Request::None;
        }
        self.requested = id;
        self.generation += 1;
        match option {
            Some(o) if o.create.is_some() => {
                log::info!(target: "mic", "{} {} loading", self.kind(), o.id);
                Request::Create(o, self.generation)
            }
            _ => Request::Publish(Swap { option, stage: None }),
        }
    }

    /// Detach (read loop ended): drops creations in flight. Returns the id whose load was dropped,
    /// to report Failed.
    pub fn reset(&mut self) -> Option<Option<&'static str>> {
        let dropped = (self.requested != self.published).then(|| {
            log::info!(target: "mic", "{} {} load dropped (detached)", self.kind(), self.requested.unwrap_or("none"));
            self.requested
        });
        self.generation += 1;
        self.requested = None;
        self.published = None;
        dropped
    }

    /// After a running stage failed: a later request for the dropped option creates it again.
    pub fn forget(&mut self, id: Option<&'static str>) {
        if self.requested == id {
            self.requested = None;
        }
        if self.published == id {
            self.published = None;
        }
    }

    /// The creation of `option` for `generation` failed: keeps the published stage. Returns whether
    /// the failure is still current (to report it).
    pub fn create_failed(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.requested = self.published;
        true
    }
}

pub(super) fn kind(slot: MicSlot) -> &'static str {
    match slot {
        MicSlot::Mode => "mode model",
        MicSlot::Enhancement => "enhancement",
    }
}

/// The stage running now (mic thread).
#[derive(Default)]
pub(super) struct Active {
    pub stage: Option<Box<dyn MicStage>>,
    /// The option whose stage runs now.
    pub option: Option<&'static MicOption>,
}

impl Active {
    /// At a frame boundary: applies a pending swap; returns whether a stage runs.
    pub fn take_swap(&mut self, pending: &Pending, slot: MicSlot) -> bool {
        if let Some(swap) = pending.try_take() {
            dispose_later(self.stage.take());
            self.stage = swap.stage;
            self.option = swap.option;
            log::info!(target: "mic", "{} -> {}", kind(slot), swap.option.map_or("off", |o| o.id));
        }
        self.stage.is_some()
    }

    /// Runs the stage on one frame. A stage that panics is dropped (the frame passes through as it
    /// is, as far as the stage got) and its option id is returned.
    pub fn run(&mut self, frame: &mut [f32], slot: MicSlot) -> Result<(), Option<&'static str>> {
        let Some(stage) = self.stage.as_mut() else { return Ok(()) };
        if catch_unwind(AssertUnwindSafe(|| stage.process(frame))).is_ok() {
            return Ok(());
        }
        let id = self.option.map(|o| o.id);
        log::error!(target: "mic", "{} {} failed while running, dropped", kind(slot), id.unwrap_or("none"));
        dispose_later(self.stage.take());
        self.option = None;
        Err(id)
    }

    /// Detach: disposes the stage.
    pub fn reset(&mut self) {
        dispose_later(self.stage.take());
        self.option = None;
    }
}

/// Stages are dropped off the mic thread (a model's release can take a while).
pub(super) fn dispose_later(stage: Option<Box<dyn MicStage>>) {
    if let Some(stage) = stage {
        let spawned = thread::Builder::new().name("mic stage drop".into()).spawn(move || {
            let _ = catch_unwind(AssertUnwindSafe(move || drop(stage)));
        });
        if let Err(e) = spawned {
            log::warn!(target: "mic", "stage drop thread not started: {e}");
        }
    }
}

/// Creates the option's stage from the app folder; a panic counts as a failure.
pub(super) fn create(option: &'static MicOption, dir: &std::path::Path) -> io::Result<Box<dyn MicStage>> {
    let Some(make) = option.create else { return Err(io::Error::other("no stage")) };
    match catch_unwind(AssertUnwindSafe(|| make(dir))) {
        Ok(result) => result,
        Err(_) => Err(io::Error::other("panicked while loading")),
    }
}

/// The load failure code: "M4" the model file is missing, unreadable or damaged, "M0" anything else
/// (a missing DLL included, as the C#'s DllNotFoundException).
pub(super) fn failure_code(e: &io::Error) -> &'static str {
    let file = matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    );
    if file && !e.to_string().to_ascii_lowercase().contains(".dll") { "M4" } else { "M0" }
}

/// For the log: what runs while a load is pending or failed.
pub(super) fn or_off(id: Option<&str>) -> &str { id.unwrap_or("off") }

