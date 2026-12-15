//! Noise-suppression models and native voice processing (`Onnx`, `Modes`, `DeepFilter.cs`, `Denoiser.cs`, `WebRtcApm.cs`, `MicCatalog.cs`).

pub mod onnx;
pub mod band_split;
pub mod spectrum16k;
pub mod nsnet2;
pub mod dpdfnet;
pub mod fast_enhancer;
pub mod dfn;
pub mod residual_filter;
pub mod deepfilter;
pub mod rnnoise;
pub mod webrtc_apm;
pub mod catalog;
