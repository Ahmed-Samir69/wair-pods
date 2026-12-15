//! Microsoft NSNet2 (`Onnx/NsNet2Stage.cs`).

use std::io;
use std::path::Path;

use super::onnx::OnnxModel;
use crate::dsp::frame_fifo::FrameFifo;
use crate::dsp::stft::{Stft, StftWindow};
use crate::stage::{FRAME, MicStage};

pub const FILE_48K: &str = "nsnet2_48k.onnx";

const MIN_GAIN: f32 = 1e-4;
const MIN_POWER: f32 = 1e-12;

/// Microsoft NSNet2 (DNS Challenge baseline; weights CC-BY-4.0, code MIT), GRU gain mask on log-power spectra,
/// streamed frame by frame after native\export\export_nsnet2.py exposed its GRU states. 48 kHz model: 960-sample
/// sqrt-Hann window zero-padded to 1024, hop 512 through a [`FrameFifo`] (delay 448 + 480 = 928 samples). Gains are
/// floored at -80 dB as upstream. No allocation per frame; one caller at a time.
pub struct NsNet2Stage {
    model: OnnxModel,
    stft: Stft,
    fifo: FrameFifo,
    block: Vec<f32>,
    spectrum: Vec<f32>,
}

impl NsNet2Stage {
    /// Loads `dir/models/nsnet2_48k.onnx` with onnxruntime.dll from `dir`.
    pub fn new(dir: &Path) -> io::Result<Self> {
        let mut model = OnnxModel::new(dir, FILE_48K, 1)?;
        let stft = Stft::with_window(1024, 512, StftWindow::SqrtHann, 960);
        if model.input().len() != stft.bins() || model.output().len() != stft.bins() {
            return Err(io::Error::other(format!("{FILE_48K}: gain tensors are not {} bins", stft.bins())));
        }
        let block = vec![0.0; stft.hop()];
        let spectrum = vec![0.0; 2 * stft.bins()];
        let fifo = FrameFifo::new(FRAME, stft.hop());
        Ok(Self { model, stft, fifo, block, spectrum })
    }
}

impl MicStage for NsNet2Stage {
    fn process(&mut self, frame: &mut [f32]) {
        self.fifo.push_input(frame);
        while self.fifo.pop_block(&mut self.block) {
            self.stft.analyze(&self.block, &mut self.spectrum);
            for (k, feature) in self.model.input().iter_mut().enumerate() {
                let (re, im) = (self.spectrum[2 * k], self.spectrum[2 * k + 1]);
                *feature = (re * re + im * im).max(MIN_POWER).log10();
            }
            self.model.run_or_panic();
            for (k, &gain) in self.model.output().iter().enumerate() {
                let g = gain.max(MIN_GAIN);
                self.spectrum[2 * k] *= g;
                self.spectrum[2 * k + 1] *= g;
            }
            self.stft.synthesize(&self.spectrum, &mut self.block);
            self.fifo.push_block(&self.block);
        }
        self.fifo.pop_output(frame);
    }
}
