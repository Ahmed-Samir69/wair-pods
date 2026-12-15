//! RNNoise (`Denoiser.cs`).

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::ptr;

use libloading::Library;

use super::catalog;
use crate::stage::FRAME;

/// Samples per RNNoise frame (10 ms at 48 kHz).
pub const FRAME_SIZE: usize = FRAME;

type Create = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ProcessFrame = unsafe extern "C" fn(*mut c_void, *mut f32, *const f32) -> f32;
type Destroy = unsafe extern "C" fn(*mut c_void);

/// RNNoise state (rnnoise.dll, default model compiled in): 480-sample 48 kHz frames, floats in 16-bit scale. One
/// caller at a time.
pub struct Denoiser {
    state: *mut c_void,
    process_frame: ProcessFrame,
    destroy: Destroy,
    _library: Library,
}

// SAFETY: an RNNoise state is used by one caller at a time and is not tied to the creating thread.
unsafe impl Send for Denoiser {}

impl Denoiser {
    /// Loads rnnoise.dll from `dir`.
    pub fn new(dir: &Path) -> io::Result<Self> {
        let library = catalog::load_library(dir, "rnnoise.dll")?;
        // SAFETY: RNNoise's C signatures; the pointers live as long as the library, which the state keeps.
        unsafe {
            let create = *catalog::symbol::<Create>(&library, b"rnnoise_create\0")?;
            let process_frame = *catalog::symbol::<ProcessFrame>(&library, b"rnnoise_process_frame\0")?;
            let destroy = *catalog::symbol::<Destroy>(&library, b"rnnoise_destroy\0")?;
            let state = create(ptr::null_mut());
            if state.is_null() {
                return Err(io::Error::other("RNNoise could not be initialized"));
            }
            Ok(Self { state, process_frame, destroy, _library: library })
        }
    }

    /// Denoises one frame and returns RNNoise's voice probability (0..1) for this input frame. The output lags the
    /// input by one frame (RNNoise's analysis window).
    pub fn process(&mut self, output: &mut [f32; FRAME_SIZE], input: &[f32; FRAME_SIZE]) -> f32 {
        // SAFETY: live state; both buffers hold one frame.
        unsafe { (self.process_frame)(self.state, output.as_mut_ptr(), input.as_ptr()) }
    }
}

impl Drop for Denoiser {
    fn drop(&mut self) {
        // SAFETY: the state came from rnnoise_create and is destroyed once.
        unsafe { (self.destroy)(self.state) }
    }
}
