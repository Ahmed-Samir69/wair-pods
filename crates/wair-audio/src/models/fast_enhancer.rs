//! FastEnhancer (`Onnx/FastEnhancerStage.cs`).

use std::io;
use std::path::Path;

use super::onnx::OnnxModel;
use crate::dsp::frame_fifo::FrameFifo;
use crate::stage::{FRAME, MicStage};

pub const T48K_FILE: &str = "fastenhancer48k_t.onnx";
pub const B48K_FILE: &str = "fastenhancer48k_b.onnx";
pub const S48K_FILE: &str = "fastenhancer48k_s.onnx";
pub const M48K_FILE: &str = "fastenhancer48k_m.onnx";
pub const L48K_FILE: &str = "fastenhancer48k_l.onnx";

/// FastEnhancer (SNU, MIT) waveform-to-waveform streaming ONNX export: per call the model takes one hop of new
/// samples (its STFT, network and overlap-add run inside the graph, with the input and output overlap as caches) and
/// returns one hop, delayed by n_fft - hop (the length of its first cache). Older exports (onnx-vd release) take the
/// whole n_fft-sample frame instead of one hop; the stage then keeps that frame as a sliding window. 48 kHz models
/// run on the stream directly; hops other than one 10 ms frame go through a [`FrameFifo`]. No allocation per frame;
/// one caller at a time.
pub struct FastEnhancerStage {
    model: OnnxModel,
    fifo: FrameFifo,
    block: Vec<f32>,
}

impl FastEnhancerStage {
    /// `file_name`: one of the `*_FILE` constants, in `dir/models` (onnxruntime.dll in `dir`).
    pub fn new(dir: &Path, file_name: &str) -> io::Result<Self> {
        let model = OnnxModel::new(dir, file_name, 1)?;
        let block = vec![0.0; model.output().len()];
        let fifo = FrameFifo::new(FRAME, block.len());
        Ok(Self { model, fifo, block })
    }
}

impl MicStage for FastEnhancerStage {
    fn process(&mut self, frame: &mut [f32]) {
        self.fifo.push_input(frame);
        let hop = self.block.len();
        while self.fifo.pop_block(&mut self.block) {
            let input = self.model.input();
            input.copy_within(hop.., 0);
            let start = input.len() - hop;
            input[start..].copy_from_slice(&self.block);
            self.model.run_or_panic();
            self.fifo.push_block(self.model.output());
        }
        self.fifo.pop_output(frame);
    }
}
