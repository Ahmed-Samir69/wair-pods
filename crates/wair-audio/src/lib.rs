//! wair-pods' audio (phase 4 of `docs/rune-rewrite-plan.md`), ported from `src/WPods/Audio` and
//! `native/helper`: the DSP blocks, the voice enhancement chain, the noise-suppression models
//! (ONNX Runtime, DeepFilterNet, RNNoise, webrtc-audio-processing behind their DLLs), the voice
//! codecs (FFmpeg, liblc3), the WASAPI mixer, and the media helpers (ear pause, conversation
//! ducking, the low-latency keep-alive).
//!
//! Native libraries stay DLLs loaded at run time (`libloading`), as the C# app loads them: a
//! missing one makes its stage fail to load, and the pipeline falls back.

pub mod codec;
pub mod dsp;
pub mod enhance;
pub mod media;
pub mod models;
pub mod pipeline;
pub mod stage;
pub mod virtual_mic;

#[cfg(windows)]
pub mod mixer;
