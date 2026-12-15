//! DPDFNet (`Onnx/DpdfNetStage.cs`).

use std::io;
use std::path::Path;

use super::onnx::OnnxModel;
use crate::dsp::stft::{Stft, StftWindow};
use crate::stage::{FRAME, MicStage};

pub const DPDF2_FILE: &str = "dpdfnet2_48khz_hr.onnx";
pub const DPDF8_FILE: &str = "dpdfnet8_48khz_hr.onnx";

/// DPDFNet (Ceva, Apache-2.0; DeepFilterNet2 + dual-path RNN blocks), streaming ONNX export: per hop the model
/// takes the spectrum of a two-hop Vorbis-windowed frame plus one flat state vector (whose ERB and spectral
/// normalization parts start from the model's metadata) and returns the enhanced spectrum. 48 kHz models only
/// (sample_rate metadata checked; 960 / 480), run on the stream directly. Delay: one hop (STFT) plus the model's own
/// 4-hop delay (confirmed by cross-correlation). No allocation per frame; one caller at a time.
pub struct DpdfNetStage {
    model: OnnxModel,
    stft: Stft,
}

impl DpdfNetStage {
    /// `file_name`: [`DPDF2_FILE`] or [`DPDF8_FILE`] in `dir/models` (onnxruntime.dll in `dir`).
    /// `intra_op_threads`: ONNX Runtime threads per operator.
    pub fn new(dir: &Path, file_name: &str, intra_op_threads: i32) -> io::Result<Self> {
        let mut model = OnnxModel::new(dir, file_name, intra_op_threads)?;
        let rate_text = model.metadata("sample_rate")?;
        let rate = rate_text.as_deref().unwrap_or("48000");
        let rate: i32 = rate.trim().parse().map_err(|_| io::Error::other(format!("{file_name}: bad sample rate {rate}")))?;
        if rate != 48000 {
            return Err(io::Error::other(format!("{file_name}: unsupported sample rate {rate}")));
        }
        let stft = Stft::with_window(2 * FRAME, FRAME, StftWindow::Vorbis, 0);
        if model.input().len() != 2 * stft.bins() {
            return Err(io::Error::other(format!(
                "{file_name}: spectrum input has {} floats, expected {}",
                model.input().len(),
                2 * stft.bins()
            )));
        }
        let erb = model.metadata("erb_norm_init")?;
        let spec = model.metadata("spec_norm_init")?;
        let state = model.state(1);
        let offset = fill(state, 0, erb.as_deref())?;
        fill(state, offset, spec.as_deref())?;
        Ok(Self { model, stft })
    }
}

impl MicStage for DpdfNetStage {
    fn process(&mut self, frame: &mut [f32]) {
        self.stft.analyze(frame, self.model.input());
        self.model.run_or_panic();
        self.stft.synthesize(self.model.output(), frame);
    }
}

/// Writes the comma-separated floats of a metadata value at `offset`; returns the offset after them.
fn fill(state: &mut [f32], mut offset: usize, values: Option<&str>) -> io::Result<usize> {
    let values = values.ok_or_else(|| io::Error::other("DPDFNet model lacks its state initialization metadata"))?;
    for part in values.split(',') {
        let value: f32 =
            part.trim().parse().map_err(|_| io::Error::other(format!("DPDFNet state metadata: bad float {part:?}")))?;
        let slot = state.get_mut(offset).ok_or_else(|| io::Error::other("DPDFNet state metadata is longer than the state"))?;
        *slot = value;
        offset += 1;
    }
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_floats_fill_the_state_in_order() {
        let mut state = [0.0f32; 6];
        let offset = fill(&mut state, 0, Some("1.5,-2,3e-1")).unwrap();
        assert_eq!(offset, 3);
        assert_eq!(fill(&mut state, offset, Some("4, 5")).unwrap(), 5);
        assert_eq!(state, [1.5, -2.0, 0.3, 4.0, 5.0, 0.0]);
        assert!(fill(&mut state, 0, None).is_err());
        assert!(fill(&mut state, 5, Some("1,2")).is_err());
    }
}
