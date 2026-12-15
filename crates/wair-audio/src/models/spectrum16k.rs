//! 16 kHz spectrum-to-spectrum models (`Onnx/Spectrum16kStage.cs`).

use std::io;
use std::path::Path;

use super::band_split::{BLOCK, BandSplit16k, HighBand};
use super::onnx::OnnxModel;
use crate::dsp::frame_fifo::FrameFifo;
use crate::dsp::stft::Stft;
use crate::stage::MicStage;

/// GTCRN (Xiaobin Rong, MIT).
pub const GTCRN_FILE: &str = "gtcrn_simple.onnx";

/// Model file of a FastEnhancer onnx-vd spec2spec export, e.g. "gtcrn".
pub fn vd_spec_file(name: &str) -> String {
    format!("fevd_{name}_spec.onnx")
}

const FFT_SIZE: usize = 512;
const HOP: usize = 256;

/// 16 kHz spectrum-to-spectrum streaming ONNX models: GTCRN by Xiaobin Rong (MIT) and the GTCRN-vd spec2spec export
/// of the FastEnhancer onnx-vd release (SNU, MIT), both with a sqrt-Hann window. Per hop the model takes the
/// 257-bin spectrum of a 512-sample frame plus its caches and returns the enhanced spectrum. Runs on the low band
/// through [`BandSplit16k`]; the hop of 256 goes through a [`FrameFifo`]. Delay at 16 kHz: (512 - 256) + FIFO
/// (256 - gcd(160, 256)) = 256 + 224 = 480 samples (30 ms), plus the band split. No allocation per frame; one caller
/// at a time.
pub struct Spectrum16kStage {
    model: OnnxModel,
    stft: Stft,
    fifo: FrameFifo,
    split: BandSplit16k,
    low: [f32; BLOCK],
    block: [f32; HOP],
}

impl Spectrum16kStage {
    /// `file_name`: [`GTCRN_FILE`] or a [`vd_spec_file`] name, in `dir/models` (onnxruntime.dll in `dir`).
    /// `high_band`: 8-24 kHz handling (the C# default is [`HighBand::GainTransfer`]).
    pub fn new(dir: &Path, file_name: &str, high_band: HighBand) -> io::Result<Self> {
        let stft = Stft::new(FFT_SIZE, HOP);
        let fifo = FrameFifo::new(BLOCK, HOP);
        let mut model = OnnxModel::new(dir, file_name, 1)?;
        if model.input().len() != 2 * stft.bins() || model.output().len() != 2 * stft.bins() {
            return Err(io::Error::other(format!("{file_name}: spectrum tensors are not {} bins", stft.bins())));
        }
        let split = BandSplit16k::new(stft.latency_samples() + fifo.latency_samples(), high_band);
        Ok(Self { model, stft, fifo, split, low: [0.0; BLOCK], block: [0.0; HOP] })
    }
}

impl MicStage for Spectrum16kStage {
    fn process(&mut self, frame: &mut [f32]) {
        self.split.split(frame, &mut self.low);
        self.fifo.push_input(&self.low);
        while self.fifo.pop_block(&mut self.block) {
            self.stft.analyze(&self.block, self.model.input());
            self.model.run_or_panic();
            self.stft.synthesize(self.model.output(), &mut self.block);
            self.fifo.push_block(&self.block);
        }
        self.fifo.pop_output(&mut self.low);
        self.split.merge(&self.low, frame);
    }
}
