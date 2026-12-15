//! FFmpeg 7.1 loaded at run time (avcodec-61, avutil-59, swresample-5): the functions, constants and
//! struct field offsets the codecs use (from `AacDecoder.cs`).

use std::ffi::{c_char, c_int, c_void};
use std::path::Path;
use std::sync::Mutex;

use libloading::Library;

pub const AVCODEC: &str = "avcodec-61.dll";
pub const AVUTIL: &str = "avutil-59.dll";
pub const SWRESAMPLE: &str = "swresample-5.dll";

/// AV_INPUT_BUFFER_PADDING_SIZE.
pub const PADDING_SIZE: usize = 64;
/// AVERROR(EAGAIN).
pub const ERROR_AGAIN: c_int = -11;
/// AV_LOG_ERROR.
pub const LOG_LEVEL_ERROR: c_int = 16;
/// AV_SAMPLE_FMT_S16.
pub const SAMPLE_FORMAT_S16: c_int = 1;
/// AV_SAMPLE_FMT_FLT (packed; mono, so one plane).
pub const SAMPLE_FORMAT_FLOAT: c_int = 3;
/// The rate every decoder resamples to, and every encoder resamples from.
pub const OUTPUT_RATE: c_int = 48_000;

// FFmpeg 7.1 x64 field offsets (avcodec-61 / avutil-59 ABI, checked with offsetof against the build
// headers).
pub const CONTEXT_EXTRADATA: usize = 72;
pub const CONTEXT_EXTRADATA_SIZE: usize = 80;
pub const CONTEXT_TIME_BASE: usize = 84;
pub const CONTEXT_SAMPLE_RATE: usize = 344;
pub const CONTEXT_SAMPLE_FORMAT: usize = 348;
pub const CONTEXT_CHANNEL_LAYOUT: usize = 352;
pub const CONTEXT_FRAME_SIZE: usize = 376;
pub const PACKET_DATA: usize = 24;
pub const PACKET_SIZE: usize = 32;
/// AVFrame.data[0] is the frame's first field.
pub const FRAME_DATA: usize = 0;
pub const FRAME_EXTENDED_DATA: usize = 96;
pub const FRAME_SAMPLES: usize = 112;
pub const FRAME_FORMAT: usize = 116;
pub const FRAME_CHANNEL_LAYOUT: usize = 408;

/// An AVChannelLayout (24 bytes), kept 8-byte aligned.
#[repr(C, align(8))]
#[derive(Default)]
pub struct ChannelLayout(pub [u8; 24]);

/// Reads a field at a byte offset of an FFmpeg struct.
///
/// # Safety
/// `base + offset` must point to a valid, aligned `T` of a live struct.
pub unsafe fn field<T: Copy>(base: *const u8, offset: usize) -> T {
    unsafe { base.add(offset).cast::<T>().read() }
}

/// Writes a field at a byte offset of an FFmpeg struct.
///
/// # Safety
/// As [`field`], and the struct must be writable.
pub unsafe fn set_field<T>(base: *mut u8, offset: usize, value: T) {
    unsafe { base.add(offset).cast::<T>().write(value) }
}

/// The FFmpeg functions the codecs call. Lives for the process once loaded.
pub struct Ffmpeg {
    pub avcodec_find_decoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
    pub avcodec_find_encoder_by_name: unsafe extern "C" fn(*const c_char) -> *const c_void,
    pub avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut u8,
    pub avcodec_open2: unsafe extern "C" fn(*mut u8, *const c_void, *mut *mut c_void) -> c_int,
    pub avcodec_free_context: unsafe extern "C" fn(*mut *mut u8),
    pub avcodec_flush_buffers: unsafe extern "C" fn(*mut u8),
    pub avcodec_send_packet: unsafe extern "C" fn(*mut u8, *const u8) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(*mut u8, *mut u8) -> c_int,
    pub avcodec_send_frame: unsafe extern "C" fn(*mut u8, *const u8) -> c_int,
    pub avcodec_receive_packet: unsafe extern "C" fn(*mut u8, *mut u8) -> c_int,
    pub av_packet_alloc: unsafe extern "C" fn() -> *mut u8,
    pub av_packet_free: unsafe extern "C" fn(*mut *mut u8),
    pub av_packet_unref: unsafe extern "C" fn(*mut u8),
    pub av_mallocz: unsafe extern "C" fn(usize) -> *mut c_void,
    pub av_log_set_level: unsafe extern "C" fn(c_int),
    pub av_frame_alloc: unsafe extern "C" fn() -> *mut u8,
    pub av_frame_free: unsafe extern "C" fn(*mut *mut u8),
    pub av_frame_get_buffer: unsafe extern "C" fn(*mut u8, c_int) -> c_int,
    pub av_frame_make_writable: unsafe extern "C" fn(*mut u8) -> c_int,
    pub av_channel_layout_default: unsafe extern "C" fn(*mut u8, c_int),
    pub av_dict_set: unsafe extern "C" fn(*mut *mut c_void, *const c_char, *const c_char, c_int) -> c_int,
    pub av_dict_free: unsafe extern "C" fn(*mut *mut c_void),
    #[allow(clippy::type_complexity)]
    pub swr_alloc_set_opts2: unsafe extern "C" fn(*mut *mut c_void, *const u8, c_int, c_int, *const u8, c_int, c_int, c_int, *mut c_void) -> c_int,
    pub swr_init: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub swr_convert: unsafe extern "C" fn(*mut c_void, *const *mut u8, c_int, *const *const u8, c_int) -> c_int,
    pub swr_free: unsafe extern "C" fn(*mut *mut c_void),
    _libraries: [Library; 3],
}

static LOADED: Mutex<Option<&'static Ffmpeg>> = Mutex::new(None);

/// The FFmpeg DLLs, loaded on first use from the app folder (`catalog::app_dir`: the executable's
/// folder, or the native build's output for a debug build), else the standard DLL search; an error
/// when one is missing or lacks a function.
pub fn api() -> Result<&'static Ffmpeg, String> {
    load(crate::models::catalog::app_dir().ok().as_deref())
}

/// Loads the FFmpeg DLLs once per process, from `dir` or (None) the standard DLL search. Once loaded,
/// every call returns the same functions; a failed load is retried on the next call.
pub fn load(dir: Option<&Path>) -> Result<&'static Ffmpeg, String> {
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(api) = *loaded {
        return Ok(api);
    }
    let api: &'static Ffmpeg = Box::leak(Box::new(Ffmpeg::open(dir)?));
    *loaded = Some(api);
    Ok(api)
}

fn open_library(dir: Option<&Path>, name: &str) -> Result<Library, String> {
    let path = dir.map_or_else(|| name.into(), |d| d.join(name));
    // SAFETY: FFmpeg's DllMain does no work that could conflict with this process.
    unsafe { Library::new(&path) }.map_err(|e| format!("{name} not loaded: {e}"))
}

macro_rules! symbol {
    ($lib:expr, $name:ident) => {
        // SAFETY: the declared signature matches FFmpeg 7.1's prototype.
        *unsafe { $lib.get(concat!(stringify!($name), "\0").as_bytes()) }.map_err(|e| format!("{} missing: {e}", stringify!($name)))?
    };
}

impl Ffmpeg {
    fn open(dir: Option<&Path>) -> Result<Self, String> {
        // avutil and swresample first: avcodec then finds them already loaded, even from `dir`.
        let avutil = open_library(dir, AVUTIL)?;
        let swresample = open_library(dir, SWRESAMPLE)?;
        let avcodec = open_library(dir, AVCODEC)?;
        Ok(Self {
            avcodec_find_decoder_by_name: symbol!(avcodec, avcodec_find_decoder_by_name),
            avcodec_find_encoder_by_name: symbol!(avcodec, avcodec_find_encoder_by_name),
            avcodec_alloc_context3: symbol!(avcodec, avcodec_alloc_context3),
            avcodec_open2: symbol!(avcodec, avcodec_open2),
            avcodec_free_context: symbol!(avcodec, avcodec_free_context),
            avcodec_flush_buffers: symbol!(avcodec, avcodec_flush_buffers),
            avcodec_send_packet: symbol!(avcodec, avcodec_send_packet),
            avcodec_receive_frame: symbol!(avcodec, avcodec_receive_frame),
            avcodec_send_frame: symbol!(avcodec, avcodec_send_frame),
            avcodec_receive_packet: symbol!(avcodec, avcodec_receive_packet),
            av_packet_alloc: symbol!(avcodec, av_packet_alloc),
            av_packet_free: symbol!(avcodec, av_packet_free),
            av_packet_unref: symbol!(avcodec, av_packet_unref),
            av_mallocz: symbol!(avutil, av_mallocz),
            av_log_set_level: symbol!(avutil, av_log_set_level),
            av_frame_alloc: symbol!(avutil, av_frame_alloc),
            av_frame_free: symbol!(avutil, av_frame_free),
            av_frame_get_buffer: symbol!(avutil, av_frame_get_buffer),
            av_frame_make_writable: symbol!(avutil, av_frame_make_writable),
            av_channel_layout_default: symbol!(avutil, av_channel_layout_default),
            av_dict_set: symbol!(avutil, av_dict_set),
            av_dict_free: symbol!(avutil, av_dict_free),
            swr_alloc_set_opts2: symbol!(swresample, swr_alloc_set_opts2),
            swr_init: symbol!(swresample, swr_init),
            swr_convert: symbol!(swresample, swr_convert),
            swr_free: symbol!(swresample, swr_free),
            _libraries: [avcodec, swresample, avutil],
        })
    }

    /// A mono 48 kHz resampler between `in` and `out` (layout, format, rate); null when FFmpeg
    /// refused it.
    ///
    /// # Safety
    /// The layouts must be valid AVChannelLayouts.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn resampler(&self, out_layout: *const u8, out_format: c_int, out_rate: c_int, in_layout: *const u8, in_format: c_int, in_rate: c_int) -> *mut c_void {
        let mut resampler = std::ptr::null_mut();
        unsafe {
            if (self.swr_alloc_set_opts2)(&mut resampler, out_layout, out_format, out_rate, in_layout, in_format, in_rate, 0, std::ptr::null_mut()) < 0 {
                return std::ptr::null_mut();
            }
            if (self.swr_init)(resampler) < 0 {
                (self.swr_free)(&mut resampler);
                return std::ptr::null_mut();
            }
        }
        resampler
    }

    /// The default (native order, nothing to uninit) mono layout.
    pub fn mono(&self) -> ChannelLayout {
        let mut layout = ChannelLayout::default();
        // SAFETY: the buffer is an AVChannelLayout's size.
        unsafe { (self.av_channel_layout_default)(layout.0.as_mut_ptr(), 1) };
        layout
    }
}

/// The native build's output (`.build\native\bin`), for the tests that need the DLLs.
#[cfg(test)]
pub(crate) fn test_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.build/native/bin")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn loads_every_function() {
        let api = load(Some(&test_dir())).unwrap();
        let name = c"sbc";
        // SAFETY: a NUL-terminated name.
        assert!(!unsafe { (api.avcodec_find_decoder_by_name)(name.as_ptr()) }.is_null());
        assert!(!unsafe { (api.avcodec_find_encoder_by_name)(name.as_ptr()) }.is_null());
        assert!(api.mono().0.iter().any(|&b| b != 0));
    }
}
