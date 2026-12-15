//! The mic models and voice enhancements (`MicCatalog.cs`), and where their native libraries and model files are
//! found.
//!
//! Everything loads from the app folder ([`app_dir`], the exe's folder, as the C# `AppContext.BaseDirectory`): the
//! DLLs (onnxruntime.dll, deepfilter.dll, rnnoise.dll, webrtc_apm.dll) and DeepFilterNet3_onnx.tar.gz in it, the
//! ONNX models in its `models` folder. Constructors take that folder, so tests can point them elsewhere.

use std::io;
use std::path::{Path, PathBuf};

use libloading::{Library, Symbol};
use wair_core::settings::MicMode;

use super::band_split::HighBand;
use super::dfn::{self, DfnStage};
use super::dpdfnet::{self, DpdfNetStage};
use super::fast_enhancer::{self, FastEnhancerStage};
use super::nsnet2::NsNet2Stage;
use super::residual_filter::ResidualFilterStage;
use super::rnnoise::Denoiser;
use super::spectrum16k::{self, Spectrum16kStage};
use super::webrtc_apm::{self, WebRtcApm};
use crate::enhance::voice;
use crate::stage::MicStage;

pub const LIGHT: &str = "light";
pub const MEDIUM: &str = "medium";
pub const HEAVY: &str = "heavy";
pub const VERY_HEAVY: &str = "veryHeavy";

/// Creates a stage from the app folder; fails when a DLL or model is missing.
pub type CreateStage = fn(&Path) -> io::Result<Box<dyn MicStage>>;

/// One entry of a mic picker. `mmacs` is the model's compute in MMAC/s (millions of multiply-adds per second of
/// audio), 0 for DSP-only stages; `weight` follows from it: "light", "medium", "heavy" or "veryHeavy" (<500,
/// 500-2500, 2500-10000, >10000 MMAC/s; DSP-only stages are "light"). `latency_ms` is the added delay. `create`
/// fails when a DLL or model is missing; `None` only for "raw" (no stage).
#[derive(Clone, Copy, Debug)]
pub struct MicOption {
    pub id: &'static str,
    pub name: &'static str,
    pub weight: &'static str,
    pub threads: u32,
    pub mmacs: u32,
    pub latency_ms: f32,
    pub create: Option<CreateStage>,
}

const fn option(
    id: &'static str,
    name: &'static str,
    weight: &'static str,
    threads: u32,
    mmacs: u32,
    latency_ms: f32,
    create: Option<CreateStage>,
) -> MicOption {
    MicOption { id, name, weight, threads, mmacs, latency_ms, create }
}

fn boxed<S: MicStage + 'static>(stage: io::Result<S>) -> io::Result<Box<dyn MicStage>> {
    Ok(Box::new(stage?))
}

// The models of each mic mode and the voice enhancements, in picker order (the user's preference order). Ids are
// stored in settings.json and sent to the UI; names are technical English (not localized). MMAC/s is counted from
// each ONNX graph (onnx-tool profile, in-model FFTs excluded) times the model's calls per second; DFN3 is its three
// graphs together. Delay is the engine agents' measurement.

pub static STANDARD: [MicOption; 2] = [
    option("gtcrn-vd", "GTCRN-vd 16k + HB gain", LIGHT, 1, 55, 35.6, Some(|d| {
        boxed(Spectrum16kStage::new(d, &spectrum16k::vd_spec_file("gtcrn"), HighBand::GainTransfer))
    })),
    option("gtcrn-hbpass", "GTCRN 16k + HB passthrough", LIGHT, 1, 62, 35.6, Some(|d| {
        boxed(Spectrum16kStage::new(d, spectrum16k::GTCRN_FILE, HighBand::Pass))
    })),
];

pub static VOICE_ISOLATION: [MicOption; 10] = [
    option("dpdfnet8-t4", "DPDFNet-8 48k, 4 threads", HEAVY, 4, 8224, 50.0, Some(|d| {
        boxed(DpdfNetStage::new(d, dpdfnet::DPDF8_FILE, 4))
    })),
    option("dpdfnet8", "DPDFNet-8 48k", HEAVY, 1, 8224, 50.0, Some(|d| boxed(DpdfNetStage::new(d, dpdfnet::DPDF8_FILE, 1)))),
    option("dpdfnet2", "DPDFNet-2 48k", HEAVY, 1, 2689, 50.0, Some(|d| boxed(DpdfNetStage::new(d, dpdfnet::DPDF2_FILE, 1)))),
    option("nsnet2", "NSNet2 48k", MEDIUM, 1, 592, 19.3, Some(|d| boxed(NsNet2Stage::new(d)))),
    option("fastenhancer-l", "FastEnhancer-L 48k", VERY_HEAVY, 1, 37549, 20.5, Some(|d| {
        boxed(FastEnhancerStage::new(d, fast_enhancer::L48K_FILE))
    })),
    option("fastenhancer-m", "FastEnhancer-M 48k", HEAVY, 1, 9628, 18.0, Some(|d| {
        boxed(FastEnhancerStage::new(d, fast_enhancer::M48K_FILE))
    })),
    option("fastenhancer-s", "FastEnhancer-S 48k", MEDIUM, 1, 2302, 20.7, Some(|d| {
        boxed(FastEnhancerStage::new(d, fast_enhancer::S48K_FILE))
    })),
    option("fastenhancer-b", "FastEnhancer-B 48k", MEDIUM, 1, 1016, 20.7, Some(|d| {
        boxed(FastEnhancerStage::new(d, fast_enhancer::B48K_FILE))
    })),
    option("fastenhancer-t", "FastEnhancer-T 48k", LIGHT, 1, 289, 20.7, Some(|d| {
        boxed(FastEnhancerStage::new(d, fast_enhancer::T48K_FILE))
    })),
    option("dfn3-residual", "DFN3 + residual filter", LIGHT, 1, 359, 40.0, Some(|d| {
        let model = DfnStage::new(d, 0.02)?;
        boxed(Ok(ResidualFilterStage::new(Some(Box::new(model)), dfn::STANDARD_LATENCY_SAMPLES)))
    })),
];

pub static WIDE_SPECTRUM: [MicOption; 3] = [
    option("webrtc-ns", "WebRTC HPF + NS very high", LIGHT, 1, 0, 7.0, Some(|d| boxed(WebRtcApm::noise_suppressor(d)))),
    option("wiener", "Residual filter (Wiener)", LIGHT, 1, 0, 10.0, Some(|_| boxed(Ok(ResidualFilterStage::new(None, 0))))),
    option("raw", "Raw", LIGHT, 1, 0, 0.0, None),
];

pub static ENHANCEMENTS: [MicOption; 3] = [
    option("appleInspired", "Apple-inspired", LIGHT, 1, 0, 0.0, Some(apple_inspired)),
    option("clearAuto", "Clear voice, auto level", LIGHT, 1, 0, 0.0, Some(|d| boxed(webrtc_apm::agc2_clean_eq(d)))),
    option("clearFull", "Clear voice, full-range level", LIGHT, 1, 0, 0.0, Some(|d| {
        boxed(webrtc_apm::agc2_full_clean_eq(d))
    })),
];

/// The Apple-inspired chain with its leveller keyed by an RNNoise state of its own (as the C# leveller owns one).
fn apple_inspired(dir: &Path) -> io::Result<Box<dyn MicStage>> {
    let mut vad = Denoiser::new(dir)?;
    let mut denoised = [0.0f32; crate::stage::FRAME];
    boxed(Ok(voice::apple_inspired(Box::new(move |frame| vad.process(&mut denoised, frame)))))
}

/// The models `mode` can run, in picker order.
pub fn models(mode: MicMode) -> &'static [MicOption] {
    match mode {
        MicMode::Standard => &STANDARD,
        MicMode::VoiceIsolation => &VOICE_ISOLATION,
        MicMode::WideSpectrum => &WIDE_SPECTRUM,
    }
}

/// The model a mode uses until the user picks another.
pub fn default_model(mode: MicMode) -> &'static str {
    match mode {
        MicMode::Standard => "gtcrn-vd",
        MicMode::VoiceIsolation => "dpdfnet8",
        MicMode::WideSpectrum => "webrtc-ns",
    }
}

/// The model `id` of `mode`'s list, or `None`.
pub fn find_model(mode: MicMode, id: &str) -> Option<&'static MicOption> {
    models(mode).iter().find(|o| o.id == id)
}

/// The voice enhancement `id`, or `None`.
pub fn find_enhancement(id: &str) -> Option<&'static MicOption> {
    ENHANCEMENTS.iter().find(|o| o.id == id)
}

/// The app folder: the running exe's folder (holds the DLLs, DeepFilterNet3_onnx.tar.gz and `models`).
/// A debug build without them there uses the native build's output (`.build\native\bin`).
pub fn app_dir() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().map(Path::to_path_buf).ok_or_else(|| io::Error::other("the exe has no folder"))?;
    if cfg!(debug_assertions) && !dir.join("onnxruntime.dll").is_file() {
        let native = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.build/native/bin");
        if native.is_dir() {
            return Ok(native);
        }
    }
    Ok(dir)
}

/// Loads the DLL `name` from `dir` (its own dependencies are looked up next to it first).
pub(crate) fn load_library(dir: &Path, name: &str) -> io::Result<Library> {
    let path = dir.join(name);
    if !path.is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("{name} not found: {}", path.display())));
    }
    #[cfg(windows)]
    // SAFETY: the app's own native libraries, whose DllMain does nothing unusual.
    let library = unsafe {
        libloading::os::windows::Library::load_with_flags(&path, libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH)
            .map(Library::from)
    };
    #[cfg(not(windows))]
    // SAFETY: as above.
    let library = unsafe { Library::new(&path) };
    library.map_err(|e| io::Error::other(format!("{name}: {e}")))
}

/// The export `name` (nul-terminated) of `library`.
///
/// # Safety
/// `T` must be the export's type.
pub(crate) unsafe fn symbol<'a, T>(library: &'a Library, name: &[u8]) -> io::Result<Symbol<'a, T>> {
    // SAFETY: the caller vouches for T.
    unsafe { library.get::<T>(name) }.map_err(|e| {
        io::Error::other(format!("missing export {}: {e}", String::from_utf8_lossy(&name[..name.len().saturating_sub(1)])))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use wair_core::settings::ENHANCEMENTS as SETTINGS_ENHANCEMENTS;

    #[test]
    fn the_catalog_lists_what_the_settings_accept() {
        for mode in MicMode::ALL {
            let ours: BTreeSet<_> = models(mode).iter().map(|o| o.id).collect();
            let settings: BTreeSet<_> = mode.models().iter().copied().collect();
            assert_eq!(ours, settings, "{mode:?}");
            assert_eq!(default_model(mode), mode.default_model(), "{mode:?}");
            assert!(find_model(mode, default_model(mode)).is_some());
        }
        let ours: Vec<_> = ENHANCEMENTS.iter().map(|o| o.id).collect();
        assert_eq!(ours, SETTINGS_ENHANCEMENTS);
        assert!(find_model(MicMode::Standard, "dpdfnet8").is_none());
        assert!(find_enhancement("clearAuto").is_some() && find_enhancement("off").is_none());
    }

    #[test]
    fn only_raw_has_no_stage() {
        for o in STANDARD.iter().chain(&VOICE_ISOLATION).chain(&WIDE_SPECTRUM).chain(&ENHANCEMENTS) {
            assert_eq!(o.create.is_none(), o.id == "raw", "{}", o.id);
        }
    }

    #[test]
    fn weights_follow_the_compute() {
        for o in STANDARD.iter().chain(&VOICE_ISOLATION).chain(&WIDE_SPECTRUM).chain(&ENHANCEMENTS) {
            let expected = match o.mmacs {
                0..500 => LIGHT,
                500..2500 => MEDIUM,
                2500..=10000 => HEAVY,
                _ => VERY_HEAVY,
            };
            assert_eq!(o.weight, expected, "{}", o.id);
        }
    }

    #[test]
    fn a_missing_library_or_model_is_an_error_not_a_crash() {
        let nowhere = std::env::temp_dir().join("wair-audio-no-such-folder");
        for o in STANDARD.iter().chain(&VOICE_ISOLATION).chain(&WIDE_SPECTRUM).chain(&ENHANCEMENTS) {
            let Some(create) = o.create else { continue };
            let result = create(&nowhere);
            if o.id == "wiener" {
                assert!(result.is_ok());
            } else {
                let error = result.err().unwrap_or_else(|| panic!("{} loaded from nowhere", o.id));
                assert_eq!(error.kind(), io::ErrorKind::NotFound, "{}: {error}", o.id);
            }
        }
    }
}

/// Tests against the real DLLs and models of a C# Release build (`cargo test -p wair-audio -- --ignored`).
#[cfg(test)]
mod native_tests {
    use super::*;
    use crate::models::deepfilter::DeepFilter;
    use crate::stage::FRAME;

    /// The native build's output, or the folder in `WAIR_NATIVE_DIR`.
    fn native_dir() -> PathBuf {
        std::env::var_os("WAIR_NATIVE_DIR").map(PathBuf::from).unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.build/native/bin")
        })
    }

    fn noise(n: usize, amplitude: f32) -> Vec<f32> {
        let mut state = 0x9e37_79b9u32;
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                amplitude * ((state as f32 / u32::MAX as f32) * 2.0 - 1.0)
            })
            .collect()
    }

    fn sine(n: usize, hz: f32, amplitude: f32) -> Vec<f32> {
        (0..n).map(|t| amplitude * (2.0 * std::f32::consts::PI * hz * t as f32 / 48000.0).sin()).collect()
    }

    fn energy(x: &[f32]) -> f64 {
        x.iter().map(|&v| v as f64 * v as f64).sum()
    }

    /// Runs `input` through the stage frame by frame.
    fn run(stage: &mut dyn MicStage, input: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(input.len());
        let mut frame = [0.0f32; FRAME];
        for chunk in input.as_chunks::<FRAME>().0 {
            frame.copy_from_slice(chunk);
            stage.process(&mut frame);
            out.extend_from_slice(&frame);
        }
        out
    }

    const SECONDS: usize = 4;

    /// Loads the option, runs a noisy sine (finite output) and noise alone (less energy out, after the first second).
    fn check(option: &MicOption, expect_less_noise: bool) {
        let dir = native_dir();
        let create = option.create.expect("a stage");
        let n = 48000 * SECONDS;
        let noisy: Vec<f32> = sine(n, 440.0, 0.1).iter().zip(noise(n, 0.03)).map(|(s, w)| s + w).collect();
        let mut stage = create(&dir).unwrap_or_else(|e| panic!("{}: {e}", option.id));
        let out = run(stage.as_mut(), &noisy);
        assert!(out.iter().all(|v| v.is_finite()), "{}: NaN or infinity in the output", option.id);

        let mut stage = create(&dir).unwrap();
        let input = noise(n, 0.03);
        let out = run(stage.as_mut(), &input);
        assert!(out.iter().all(|v| v.is_finite()), "{}: NaN or infinity in the output", option.id);
        let ratio = energy(&out[48000..]) / energy(&input[48000..]);
        println!("{}: noise energy out / in = {ratio:.4} ({:.1} dB)", option.id, 10.0 * ratio.log10());
        if expect_less_noise {
            assert!(ratio < 0.9, "{}: noise energy ratio {ratio}", option.id);
        }
    }

    #[test]
    #[ignore = "needs the native DLLs and models of a C# Release build"]
    fn every_model_loads_and_suppresses_noise() {
        for o in STANDARD.iter().chain(&VOICE_ISOLATION).chain(&WIDE_SPECTRUM) {
            if o.create.is_some() {
                check(o, true);
            }
        }
    }

    #[test]
    #[ignore = "needs the native DLLs of a C# Release build"]
    fn every_enhancement_loads_and_stays_finite() {
        for o in &ENHANCEMENTS {
            check(o, false);
        }
    }

    #[test]
    #[ignore = "needs rnnoise.dll of a C# Release build"]
    fn rnnoise_denoises_and_reports_a_voice_probability() {
        let mut denoiser = Denoiser::new(&native_dir()).unwrap();
        let input = noise(48000 * SECONDS, 0.03 * 32768.0);
        let mut output = Vec::new();
        let mut out = [0.0f32; FRAME];
        for chunk in input.as_chunks::<FRAME>().0 {
            let p = denoiser.process(&mut out, chunk);
            assert!((0.0..=1.0).contains(&p), "voice probability {p}");
            output.extend_from_slice(&out);
        }
        assert!(output.iter().all(|v| v.is_finite()));
        let ratio = energy(&output[48000..]) / energy(&input[48000..]);
        println!("rnnoise: noise energy out / in = {ratio:.4}");
        assert!(ratio < 0.9);
    }

    #[test]
    #[ignore = "needs deepfilter.dll and its model from a C# Release build"]
    fn deepfilter_runs_without_post_filter() {
        let mut filter = DeepFilter::new(&native_dir()).unwrap();
        let input = noise(48000 * SECONDS, 0.03);
        let mut output = Vec::new();
        let mut out = [0.0f32; FRAME];
        for chunk in input.as_chunks::<FRAME>().0 {
            let snr = filter.process(&mut out, chunk);
            assert!(snr.is_finite());
            output.extend_from_slice(&out);
        }
        assert!(output.iter().all(|v| v.is_finite()));
        let ratio = energy(&output[48000..]) / energy(&input[48000..]);
        println!("deepfilter: noise energy out / in = {ratio:.4}");
        assert!(ratio < 0.9);
    }

    #[test]
    #[ignore = "needs onnxruntime.dll and a model from a C# Release build"]
    fn onnx_metadata_is_read() {
        let model = crate::models::onnx::OnnxModel::new(&native_dir(), dpdfnet::DPDF2_FILE, 1).unwrap();
        assert_eq!(model.metadata("sample_rate").unwrap().as_deref(), Some("48000"));
        assert!(model.metadata("no such key").unwrap().is_none());
        assert!(crate::models::onnx::OnnxModel::new(&native_dir(), "missing.onnx", 1).is_err());
    }
}
