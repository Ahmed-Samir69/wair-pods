//! A mic processing step (`MicStage.cs`, `MicChain.cs`).

/// Samples per frame: 10 ms at 48 kHz.
pub const FRAME: usize = 480;
/// The pipeline's sample rate.
pub const RATE: u32 = 48_000;

/// One processing step of a mic mode model or a voice enhancement: 480-sample 48 kHz mono float
/// frames (-1..1 full scale), processed in place, one caller at a time, no allocation per frame.
/// Created when selected; creation fails when it cannot load (missing DLL or model) and the caller
/// falls back.
pub trait MicStage: Send {
    fn process(&mut self, frame: &mut [f32]);
}

/// Stages run one after another.
pub struct Chain(pub Vec<Box<dyn MicStage>>);

impl MicStage for Chain {
    fn process(&mut self, frame: &mut [f32]) {
        for s in &mut self.0 {
            s.process(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scale(f32);
    impl MicStage for Scale {
        fn process(&mut self, frame: &mut [f32]) {
            frame.iter_mut().for_each(|s| *s *= self.0);
        }
    }

    #[test]
    fn a_chain_runs_its_stages_in_order() {
        let mut c = Chain(vec![Box::new(Scale(2.0)), Box::new(Scale(0.25))]);
        let mut f = [1.0f32; FRAME];
        c.process(&mut f);
        assert!(f.iter().all(|&s| (s - 0.5).abs() < 1e-6));
    }
}
