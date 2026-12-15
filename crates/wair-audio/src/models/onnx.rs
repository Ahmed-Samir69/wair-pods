//! ONNX Runtime session (`Onnx/OnnxModel.cs`): onnxruntime.dll's C API (`OrtGetApiBase` -> `OrtApi` function
//! table), loaded at run time.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io;
use std::path::Path;
use std::ptr;
use std::sync::Mutex;

use libloading::Library;

use super::catalog;

/// Folder of the model files, under the app folder.
pub const MODEL_FOLDER: &str = "models";

const API_VERSION: u32 = 20;
const LOGGING_LEVEL_WARNING: i32 = 2;
const GRAPH_OPTIMIZATION_ALL: i32 = 99;
const ARENA_ALLOCATOR: i32 = 1;
const MEM_TYPE_DEFAULT: i32 = 0;
const ELEMENT_FLOAT: i32 = 1;

// Slots in the OrtApi function table (append-only ABI, checked against onnxruntime_c_api.h of v1.31.0).
const GET_ERROR_MESSAGE: usize = 2;
const CREATE_ENV: usize = 3;
const CREATE_SESSION: usize = 7;
const RUN: usize = 9;
const CREATE_SESSION_OPTIONS: usize = 10;
const SET_GRAPH_OPTIMIZATION_LEVEL: usize = 23;
const SET_INTRA_OP_NUM_THREADS: usize = 24;
const SET_INTER_OP_NUM_THREADS: usize = 25;
const SESSION_GET_INPUT_COUNT: usize = 30;
const SESSION_GET_OUTPUT_COUNT: usize = 31;
const SESSION_GET_INPUT_TYPE_INFO: usize = 33;
const SESSION_GET_OUTPUT_TYPE_INFO: usize = 34;
const SESSION_GET_INPUT_NAME: usize = 36;
const SESSION_GET_OUTPUT_NAME: usize = 37;
const CREATE_TENSOR_WITH_DATA: usize = 49;
const CAST_TYPE_INFO_TO_TENSOR_INFO: usize = 55;
const GET_TENSOR_ELEMENT_TYPE: usize = 60;
const GET_DIMENSIONS_COUNT: usize = 61;
const GET_DIMENSIONS: usize = 62;
const CREATE_CPU_MEMORY_INFO: usize = 69;
const ALLOCATOR_FREE: usize = 76;
const GET_ALLOCATOR_WITH_DEFAULT_OPTIONS: usize = 78;
const RELEASE_STATUS: usize = 93;
const RELEASE_MEMORY_INFO: usize = 94;
const RELEASE_SESSION: usize = 95;
const RELEASE_VALUE: usize = 96;
const RELEASE_TYPE_INFO: usize = 98;
const RELEASE_SESSION_OPTIONS: usize = 100;
const SESSION_GET_MODEL_METADATA: usize = 111;
const LOOKUP_CUSTOM_METADATA_MAP: usize = 116;
const RELEASE_MODEL_METADATA: usize = 118;
const ADD_SESSION_CONFIG_ENTRY: usize = 130;

type Ptr = *mut c_void;
/// `OrtStatus*`: null on success.
type Status = Ptr;

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const *const c_void,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

/// The process-wide runtime: the API table, one environment and the default allocator (created once, kept for the
/// life of the process, like the C# statics).
struct Ort {
    api: *const *const c_void,
    env: Ptr,
    allocator: Ptr,
    _library: Library,
}

// SAFETY: the API table is immutable; the environment and the default allocator are thread-safe in ONNX Runtime.
unsafe impl Send for Ort {}
unsafe impl Sync for Ort {}

static ORT: Mutex<Option<&'static Ort>> = Mutex::new(None);

impl Ort {
    /// Function `slot` of the API table as the function pointer type `F`.
    ///
    /// # Safety
    /// `F` must be the slot's C signature.
    unsafe fn f<F: Copy>(&self, slot: usize) -> F {
        // SAFETY: the table holds at least the slots of API_VERSION; F is a function pointer of the same size.
        unsafe { std::mem::transmute_copy::<*const c_void, F>(&*self.api.add(slot)) }
    }

    /// Turns a status into a result, releasing it.
    fn check(&self, status: Status) -> io::Result<()> {
        if status.is_null() {
            return Ok(());
        }
        // SAFETY: slot signatures from onnxruntime_c_api.h; status is a live OrtStatus.
        unsafe {
            let message = self.f::<unsafe extern "system" fn(Status) -> *const c_char>(GET_ERROR_MESSAGE)(status);
            let message =
                if message.is_null() { "unknown error".into() } else { CStr::from_ptr(message).to_string_lossy().into_owned() };
            self.f::<unsafe extern "system" fn(Status)>(RELEASE_STATUS)(status);
            Err(io::Error::other(format!("ONNX Runtime: {message}")))
        }
    }

    /// The runtime, loading onnxruntime.dll from `dir` on first use (a failed load is retried next time).
    fn get(dir: &Path) -> io::Result<&'static Ort> {
        let mut ort = ORT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ort) = *ort {
            return Ok(ort);
        }
        let library = catalog::load_library(dir, "onnxruntime.dll")?;
        // SAFETY: OrtGetApiBase's C signature; the returned table and strings live as long as the library.
        unsafe {
            let get_api_base = library
                .get::<unsafe extern "system" fn() -> *const OrtApiBase>(b"OrtGetApiBase\0")
                .map_err(|e| io::Error::other(format!("onnxruntime.dll: {e}")))?;
            let base = &*get_api_base();
            let api = (base.get_api)(API_VERSION);
            if api.is_null() {
                let version = CStr::from_ptr((base.get_version_string)()).to_string_lossy();
                return Err(io::Error::other(format!("onnxruntime.dll {version} lacks API {API_VERSION}")));
            }
            let mut runtime = Ort { api, env: ptr::null_mut(), allocator: ptr::null_mut(), _library: library };
            let mut env = ptr::null_mut();
            runtime.check(runtime.f::<unsafe extern "system" fn(i32, *const c_char, *mut Ptr) -> Status>(CREATE_ENV)(
                LOGGING_LEVEL_WARNING,
                c"wpods".as_ptr(),
                &mut env,
            ))?;
            let mut allocator = ptr::null_mut();
            runtime.check(
                runtime.f::<unsafe extern "system" fn(*mut Ptr) -> Status>(GET_ALLOCATOR_WITH_DEFAULT_OPTIONS)(
                    &mut allocator,
                ),
            )?;
            runtime.env = env;
            runtime.allocator = allocator;
            let runtime: &'static Ort = Box::leak(Box::new(runtime));
            *ort = Some(runtime);
            Ok(runtime)
        }
    }
}

/// One ONNX Runtime session (CPU execution provider) of a streaming model whose tensors are all float with static
/// shapes (a dynamic dimension counts as 1). Every input and output gets a buffer at creation
/// ([`input`](Self::input), [`output`](Self::output)). Convention of every model used here: tensor 0 is the signal,
/// inputs 1..n are recurrent states that the next [`run`](Self::run) takes from outputs 1..n (same index, same
/// shape; the buffers are swapped, not copied). States start at zero; [`state`](Self::state) exposes them for other
/// initial values. Models load from the `models` folder of the app folder. No allocation per `run`; one caller at a
/// time.
pub struct OnnxModel {
    ort: &'static Ort,
    session: Ptr,
    /// Input names then output names (allocated by ONNX Runtime).
    names: Vec<*mut c_char>,
    /// Buffers bound to the tensors in `values`, same order as `names`.
    buffers: Vec<Vec<f32>>,
    values: Vec<Ptr>,
    input_count: usize,
}

// SAFETY: the session and its values are used by one caller at a time; nothing is tied to the creating thread.
unsafe impl Send for OnnxModel {}

impl OnnxModel {
    /// Opens `dir/models/file_name` with onnxruntime.dll from `dir`. `intra_op_threads`: threads per operator (1 =
    /// run on the caller's thread only). Fails when the DLL or the model is missing, or the model does not follow
    /// the convention.
    pub fn new(dir: &Path, file_name: &str, intra_op_threads: i32) -> io::Result<Self> {
        let path = dir.join(MODEL_FOLDER).join(file_name);
        if !path.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("ONNX model not found: {}", path.display())));
        }
        let ort = Ort::get(dir)?;
        let mut model =
            Self { ort, session: ptr::null_mut(), names: Vec::new(), buffers: Vec::new(), values: Vec::new(), input_count: 0 };
        model.open(&path, file_name, intra_op_threads)?;
        Ok(model)
    }

    fn open(&mut self, path: &Path, file_name: &str, intra_op_threads: i32) -> io::Result<()> {
        let ort = self.ort;
        // SAFETY: slot signatures from onnxruntime_c_api.h; every handle passed is live.
        unsafe {
            let mut options = ptr::null_mut();
            ort.check(ort.f::<unsafe extern "system" fn(*mut Ptr) -> Status>(CREATE_SESSION_OPTIONS)(&mut options))?;
            let created = (|| {
                let set_int = |slot, value| ort.check(ort.f::<unsafe extern "system" fn(Ptr, i32) -> Status>(slot)(options, value));
                set_int(SET_GRAPH_OPTIMIZATION_LEVEL, GRAPH_OPTIMIZATION_ALL)?;
                set_int(SET_INTRA_OP_NUM_THREADS, intra_op_threads)?;
                set_int(SET_INTER_OP_NUM_THREADS, 1)?;
                let add_entry = |key: &CStr, value: &CStr| {
                    ort.check(ort.f::<unsafe extern "system" fn(Ptr, *const c_char, *const c_char) -> Status>(
                        ADD_SESSION_CONFIG_ENTRY,
                    )(options, key.as_ptr(), value.as_ptr()))
                };
                // Worker threads sleep between the 10 ms frames instead of spinning on a core.
                add_entry(c"session.intra_op.allow_spinning", c"0")?;
                // Denormals as zero: some models (FRCRN, chunk models) run several times slower on subnormal floats.
                add_entry(c"session.set_denormal_as_zero", c"1")?;
                let wide = wide_path(path);
                let mut session = ptr::null_mut();
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *const OrtChar, Ptr, *mut Ptr) -> Status>(CREATE_SESSION)(
                    ort.env,
                    wide.as_ptr(),
                    options,
                    &mut session,
                ))?;
                Ok::<_, io::Error>(session)
            })();
            ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_SESSION_OPTIONS)(options);
            self.session = created?;

            let mut inputs = 0usize;
            let mut outputs = 0usize;
            ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut usize) -> Status>(SESSION_GET_INPUT_COUNT)(
                self.session,
                &mut inputs,
            ))?;
            ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut usize) -> Status>(SESSION_GET_OUTPUT_COUNT)(
                self.session,
                &mut outputs,
            ))?;
            self.input_count = inputs;
            let count = inputs + outputs;

            let mut memory_info = ptr::null_mut();
            ort.check(ort.f::<unsafe extern "system" fn(i32, i32, *mut Ptr) -> Status>(CREATE_CPU_MEMORY_INFO)(
                ARENA_ALLOCATOR,
                MEM_TYPE_DEFAULT,
                &mut memory_info,
            ))?;
            let bound = (|| {
                for i in 0..count {
                    let input = i < inputs;
                    let index = if input { i } else { i - inputs };
                    let mut name = ptr::null_mut();
                    ort.check(ort.f::<unsafe extern "system" fn(Ptr, usize, Ptr, *mut *mut c_char) -> Status>(
                        if input { SESSION_GET_INPUT_NAME } else { SESSION_GET_OUTPUT_NAME },
                    )(self.session, index, ort.allocator, &mut name))?;
                    self.names.push(name);
                    self.bind_tensor(i, index, input, memory_info)?;
                }
                Ok::<_, io::Error>(())
            })();
            ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_MEMORY_INFO)(memory_info);
            bound?;
        }

        if self.input_count != self.buffers.len() - self.input_count {
            return Err(io::Error::other(format!(
                "{file_name}: {} inputs but {} outputs",
                self.input_count,
                self.buffers.len() - self.input_count
            )));
        }
        for i in 1..self.input_count {
            if self.buffers[i].len() != self.buffers[self.input_count + i].len() {
                return Err(io::Error::other(format!("{file_name}: state {i} input and output sizes differ")));
            }
        }
        Ok(())
    }

    /// Reads the tensor shape of slot `i` and creates its buffer and OrtValue.
    ///
    /// # Safety
    /// `memory_info` must be a live OrtMemoryInfo; the session must be open.
    unsafe fn bind_tensor(&mut self, i: usize, index: usize, input: bool, memory_info: Ptr) -> io::Result<()> {
        let ort = self.ort;
        // SAFETY: slot signatures from onnxruntime_c_api.h; the buffer outlives its OrtValue (both released in drop,
        // value first) and its heap block never moves.
        unsafe {
            let mut type_info = ptr::null_mut();
            ort.check(ort.f::<unsafe extern "system" fn(Ptr, usize, *mut Ptr) -> Status>(if input {
                SESSION_GET_INPUT_TYPE_INFO
            } else {
                SESSION_GET_OUTPUT_TYPE_INFO
            })(self.session, index, &mut type_info))?;
            let result = (|| {
                let mut tensor_info = ptr::null_mut();
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut Ptr) -> Status>(CAST_TYPE_INFO_TO_TENSOR_INFO)(
                    type_info,
                    &mut tensor_info,
                ))?;
                if tensor_info.is_null() {
                    return Err(io::Error::other(format!("ONNX tensor {i} is not a tensor")));
                }
                let mut element = 0i32;
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut i32) -> Status>(GET_TENSOR_ELEMENT_TYPE)(
                    tensor_info,
                    &mut element,
                ))?;
                if element != ELEMENT_FLOAT {
                    return Err(io::Error::other(format!("ONNX tensor {i} is not float")));
                }
                let mut rank = 0usize;
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut usize) -> Status>(GET_DIMENSIONS_COUNT)(
                    tensor_info,
                    &mut rank,
                ))?;
                let mut shape = vec![0i64; rank];
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut i64, usize) -> Status>(GET_DIMENSIONS)(
                    tensor_info,
                    shape.as_mut_ptr(),
                    rank,
                ))?;
                let mut length = 1i64;
                for d in shape.iter_mut() {
                    if *d < 1 {
                        *d = 1;
                    }
                    length *= *d;
                }
                let mut buffer = vec![0f32; length as usize];
                let mut value = ptr::null_mut();
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut c_void, usize, *const i64, usize, i32, *mut Ptr) -> Status>(
                    CREATE_TENSOR_WITH_DATA,
                )(
                    memory_info,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() * size_of::<f32>(),
                    shape.as_ptr(),
                    rank,
                    ELEMENT_FLOAT,
                    &mut value,
                ))?;
                self.buffers.push(buffer);
                self.values.push(value);
                Ok(())
            })();
            ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_TYPE_INFO)(type_info);
            result
        }
    }

    /// Buffer bound to input tensor 0 (the signal); fill it before [`run`](Self::run).
    pub fn input(&mut self) -> &mut [f32] {
        &mut self.buffers[0]
    }

    /// Buffer bound to output tensor 0 (the signal); read it after [`run`](Self::run).
    pub fn output(&self) -> &[f32] {
        &self.buffers[self.input_count]
    }

    /// Current buffer of recurrent state input `index` (1..n); valid until the next [`run`](Self::run).
    pub fn state(&mut self, index: usize) -> &mut [f32] {
        assert!((1..self.input_count).contains(&index), "state index out of range");
        &mut self.buffers[index]
    }

    /// Runs the model once, then makes the state outputs the next run's state inputs.
    pub fn run(&mut self) -> io::Result<()> {
        let ort = self.ort;
        let n = self.input_count;
        // SAFETY: Run's C signature; names and values hold n inputs then n outputs, all live.
        unsafe {
            ort.check(ort.f::<unsafe extern "system" fn(
                Ptr,
                *const c_void,
                *const *const c_char,
                *const Ptr,
                usize,
                *const *const c_char,
                usize,
                *mut Ptr,
            ) -> Status>(RUN)(
                self.session,
                ptr::null(),
                self.names.as_ptr().cast(),
                self.values.as_ptr(),
                n,
                self.names.as_ptr().add(n).cast(),
                n,
                self.values.as_mut_ptr().add(n),
            ))?;
        }
        for i in 1..n {
            self.values.swap(i, n + i);
            self.buffers.swap(i, n + i);
        }
        Ok(())
    }

    /// Custom metadata value of the model, or `None` when the key is absent.
    pub fn metadata(&self, key: &str) -> io::Result<Option<String>> {
        let ort = self.ort;
        let key = CString::new(key).map_err(io::Error::other)?;
        // SAFETY: slot signatures from onnxruntime_c_api.h; the value is freed with the allocator that made it.
        unsafe {
            let mut metadata = ptr::null_mut();
            ort.check(ort.f::<unsafe extern "system" fn(Ptr, *mut Ptr) -> Status>(SESSION_GET_MODEL_METADATA)(
                self.session,
                &mut metadata,
            ))?;
            let result = (|| {
                let mut value: *mut c_char = ptr::null_mut();
                ort.check(ort.f::<unsafe extern "system" fn(Ptr, Ptr, *const c_char, *mut *mut c_char) -> Status>(
                    LOOKUP_CUSTOM_METADATA_MAP,
                )(metadata, ort.allocator, key.as_ptr(), &mut value))?;
                if value.is_null() {
                    return Ok(None);
                }
                let text = CStr::from_ptr(value).to_string_lossy().into_owned();
                ort.f::<unsafe extern "system" fn(Ptr, *mut c_void) -> Status>(ALLOCATOR_FREE)(ort.allocator, value.cast());
                Ok(Some(text))
            })();
            ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_MODEL_METADATA)(metadata);
            result
        }
    }

    /// Runs the model like [`run`](Self::run) and panics when ONNX Runtime fails (the pipeline drops a stage that
    /// panics, as the C# pipeline drops a stage that throws).
    pub(crate) fn run_or_panic(&mut self) {
        if let Err(e) = self.run() {
            panic!("{e}");
        }
    }
}

impl Drop for OnnxModel {
    fn drop(&mut self) {
        let ort = self.ort;
        // SAFETY: slot signatures from onnxruntime_c_api.h; each handle is released once.
        unsafe {
            for &value in &self.values {
                ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_VALUE)(value);
            }
            for &name in &self.names {
                ort.f::<unsafe extern "system" fn(Ptr, *mut c_void) -> Status>(ALLOCATOR_FREE)(ort.allocator, name.cast());
            }
            if !self.session.is_null() {
                ort.f::<unsafe extern "system" fn(Ptr)>(RELEASE_SESSION)(self.session);
            }
        }
    }
}

/// `ORTCHAR_T`: UTF-16 on Windows, UTF-8 elsewhere.
#[cfg(windows)]
type OrtChar = u16;
#[cfg(not(windows))]
type OrtChar = c_char;

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(not(windows))]
fn wide_path(path: &Path) -> Vec<c_char> {
    path.to_string_lossy().bytes().map(|b| b as c_char).chain(std::iter::once(0)).collect()
}
