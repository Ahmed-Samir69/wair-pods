//! DeepFilterNet 3 through libDF's C API (`DeepFilter.cs`).

use std::ffi::{CString, c_char, c_void};
use std::fs;
use std::io;
use std::path::Path;

use libloading::Library;

use super::catalog;
use crate::stage::FRAME;

/// Model archive, in the app folder.
pub const MODEL_FILE: &str = "DeepFilterNet3_onnx.tar.gz";

/// >= 100 dB = no limit in libDF (full suppression).
const ATTENUATION_LIMIT_DB: f32 = 100.0;

/// Length of models/DeepFilterNet3_onnx.tar.gz in the libDF v0.5.6 source tarball (native/build-deepfilter.ps1).
/// No SHA-256 is pinned for the model alone (only for the whole tarball), so the length is checked instead.
const MODEL_LENGTH: u64 = 7_983_136;

type Create = unsafe extern "C" fn(*const c_char, f32) -> *mut c_void;
type GetFrameLength = unsafe extern "C" fn(*mut c_void) -> usize;
type SetPostFilterBeta = unsafe extern "C" fn(*mut c_void, f32);
type ProcessFrame = unsafe extern "C" fn(*mut c_void, *const f32, *mut f32) -> f32;
type Free = unsafe extern "C" fn(*mut c_void);

/// DeepFilterNet 3 (deepfilter.dll = unmodified libDF v0.5.6 C API, model `DeepFilterNet3_onnx.tar.gz` in the app
/// folder): 480-sample 48 kHz frames (hop size checked at creation), floats in -1..1. No attenuation limit, post
/// filter off until set, libDF stage thresholds (-10 / 30 / 20 dB). The output lags the input by the STFT window plus
/// the model lookahead. One caller at a time.
pub struct DeepFilter {
    state: *mut c_void,
    set_post_filter_beta: SetPostFilterBeta,
    process_frame: ProcessFrame,
    free: Free,
    _library: Library,
}

// SAFETY: a libDF state is used by one caller at a time and is not tied to the creating thread.
unsafe impl Send for DeepFilter {}

impl DeepFilter {
    /// Loads deepfilter.dll and the model from `dir`.
    pub fn new(dir: &Path) -> io::Result<Self> {
        let path = dir.join(MODEL_FILE);
        // df_create aborts the process (Rust panic across the C API) when the model cannot be loaded, so a missing,
        // unreadable or truncated file is refused here.
        let length = fs::File::open(&path)?.metadata()?.len();
        if length != MODEL_LENGTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("DeepFilterNet model is {length} bytes, expected {MODEL_LENGTH}: {}", path.display()),
            ));
        }
        let library = catalog::load_library(dir, "deepfilter.dll")?;
        // SAFETY: the libDF v0.5.6 C signatures; the pointers live as long as the library, which the state keeps.
        unsafe {
            let create = *catalog::symbol::<Create>(&library, b"df_create\0")?;
            let get_frame_length = *catalog::symbol::<GetFrameLength>(&library, b"df_get_frame_length\0")?;
            let set_post_filter_beta = *catalog::symbol::<SetPostFilterBeta>(&library, b"df_set_post_filter_beta\0")?;
            let process_frame = *catalog::symbol::<ProcessFrame>(&library, b"df_process_frame\0")?;
            let free = *catalog::symbol::<Free>(&library, b"df_free\0")?;
            let utf8 = CString::new(path.to_string_lossy().into_owned()).map_err(io::Error::other)?;
            let state = create(utf8.as_ptr(), ATTENUATION_LIMIT_DB);
            if state.is_null() {
                return Err(io::Error::other("DeepFilterNet could not be initialized"));
            }
            let filter = Self { state, set_post_filter_beta, process_frame, free, _library: library };
            let hop = get_frame_length(filter.state);
            if hop != FRAME {
                return Err(io::Error::other(format!("DeepFilterNet hop size {hop}, expected {FRAME}")));
            }
            Ok(filter)
        }
    }

    /// Enhances one 480-sample frame; returns the local SNR estimate in dB.
    pub fn process(&mut self, output: &mut [f32; FRAME], input: &[f32; FRAME]) -> f32 {
        // SAFETY: live state; both buffers hold the checked hop size.
        unsafe { (self.process_frame)(self.state, input.as_ptr(), output.as_mut_ptr()) }
    }

    /// Post filter strength (libDF suggests 0..0.05); 0 turns it off.
    pub fn set_post_filter_beta(&mut self, beta: f32) {
        // SAFETY: live state.
        unsafe { (self.set_post_filter_beta)(self.state, beta) }
    }
}

impl Drop for DeepFilter {
    fn drop(&mut self) {
        // SAFETY: the state came from df_create and is freed once.
        unsafe { (self.free)(self.state) }
    }
}
