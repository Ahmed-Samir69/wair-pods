//! DeepFilterNet 3 stage (`Modes/DfnStage.cs`).

use std::io;
use std::path::Path;

use super::deepfilter::DeepFilter;
use crate::stage::{FRAME, MicStage};

/// Measured input-to-output delay of the standard model (10 ms STFT + 2 frames lookahead).
pub const STANDARD_LATENCY_SAMPLES: usize = 1440;

/// DeepFilterNet 3 stage, no speech gate: one [`DeepFilter`] state with the standard model, no attenuation limit,
/// optional post filter and the libDF stage thresholds. One caller at a time, no allocation per frame.
pub struct DfnStage {
    deep_filter: DeepFilter,
    output: [f32; FRAME],
}

impl DfnStage {
    /// `post_filter_beta`: libDF post filter strength (0.02 = libDF default when on, 0.05 = strongest suggested);
    /// 0 = off. deepfilter.dll and the model come from `dir`.
    pub fn new(dir: &Path, post_filter_beta: f32) -> io::Result<Self> {
        let mut deep_filter = DeepFilter::new(dir)?;
        if post_filter_beta > 0.0 {
            deep_filter.set_post_filter_beta(post_filter_beta);
        }
        Ok(Self { deep_filter, output: [0.0; FRAME] })
    }
}

impl MicStage for DfnStage {
    fn process(&mut self, frame: &mut [f32]) {
        let input: &[f32; FRAME] = (&*frame).try_into().expect("a mic frame is 480 samples");
        let _ = self.deep_filter.process(&mut self.output, input);
        frame.copy_from_slice(&self.output);
    }
}
