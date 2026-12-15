//! Frame re-blocking (`Dsp/FrameFifo.cs`).

/// Re-blocks a stream of fixed-size frames (e.g. 480 samples per 10 ms) into blocks of another size (a model hop)
/// and back. Per frame: [`push_input`](Self::push_input) once, then [`pop_block`](Self::pop_block) /
/// [`push_block`](Self::push_block) while a block is available, then [`pop_output`](Self::pop_output) once. The
/// output starts with [`latency_samples`](Self::latency_samples) zeros (hop - gcd(frame_size, hop), the least that
/// keeps a full frame always ready), so the round trip adds exactly that delay. No allocation per call; one caller
/// at a time.
pub struct FrameFifo {
    frame_size: usize,
    hop: usize,
    latency: usize,
    input: Vec<f32>,
    output: Vec<f32>,
    input_count: usize,
    output_count: usize,
}

impl FrameFifo {
    /// `frame_size`: samples per `push_input` / `pop_output` call; `hop`: samples per `pop_block` / `push_block`
    /// call. Panics when either is zero.
    pub fn new(frame_size: usize, hop: usize) -> Self {
        assert!(frame_size >= 1 && hop >= 1, "frame size and hop must be positive");
        let latency = hop - gcd(frame_size, hop);
        Self {
            frame_size,
            hop,
            latency,
            input: vec![0.0; frame_size + hop],
            output: vec![0.0; latency + frame_size + hop],
            input_count: 0,
            output_count: latency,
        }
    }

    pub fn frame_size(&self) -> usize {
        self.frame_size
    }

    pub fn hop(&self) -> usize {
        self.hop
    }

    /// Delay added by the re-blocking, in samples.
    pub fn latency_samples(&self) -> usize {
        self.latency
    }

    /// Appends one input frame (`frame_size` samples).
    pub fn push_input(&mut self, frame: &[f32]) {
        assert_eq!(frame.len(), self.frame_size, "push_input takes frame_size samples");
        self.input[self.input_count..self.input_count + self.frame_size].copy_from_slice(frame);
        self.input_count += self.frame_size;
    }

    /// Moves the next `hop` input samples into `block`; false when fewer are buffered.
    pub fn pop_block(&mut self, block: &mut [f32]) -> bool {
        assert_eq!(block.len(), self.hop, "pop_block writes hop samples");
        if self.input_count < self.hop {
            return false;
        }
        block.copy_from_slice(&self.input[..self.hop]);
        self.input_count -= self.hop;
        self.input.copy_within(self.hop..self.hop + self.input_count, 0);
        true
    }

    /// Appends one processed block (`hop` samples).
    pub fn push_block(&mut self, block: &[f32]) {
        assert_eq!(block.len(), self.hop, "push_block takes hop samples");
        self.output[self.output_count..self.output_count + self.hop].copy_from_slice(block);
        self.output_count += self.hop;
    }

    /// Moves the next `frame_size` processed samples into `frame`. Panics when a block is still unprocessed.
    pub fn pop_output(&mut self, frame: &mut [f32]) {
        assert_eq!(frame.len(), self.frame_size, "pop_output writes frame_size samples");
        assert!(self.output_count >= self.frame_size, "pop_output needs every available block processed first");
        frame.copy_from_slice(&self.output[..self.frame_size]);
        self.output_count -= self.frame_size;
        self.output.copy_within(self.frame_size..self.frame_size + self.output_count, 0);
    }
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a counting ramp through the FIFO with `process` on each block; returns the output stream.
    fn run(frame: usize, hop: usize, frames: usize, process: impl Fn(&mut [f32])) -> (Vec<f32>, usize) {
        let mut fifo = FrameFifo::new(frame, hop);
        let mut block = vec![0.0; hop];
        let mut out = Vec::new();
        let mut buf = vec![0.0; frame];
        let mut next = 1.0f32;
        for _ in 0..frames {
            for s in buf.iter_mut() {
                *s = next;
                next += 1.0;
            }
            fifo.push_input(&buf);
            while fifo.pop_block(&mut block) {
                process(&mut block);
                fifo.push_block(&block);
            }
            fifo.pop_output(&mut buf);
            out.extend_from_slice(&buf);
        }
        (out, fifo.latency_samples())
    }

    #[test]
    fn the_stream_comes_out_in_order_delayed_by_the_latency() {
        for (frame, hop) in [(480, 512), (160, 256), (480, 480), (480, 160), (480, 1024), (100, 7), (7, 100), (480, 960)] {
            let (out, latency) = run(frame, hop, 50, |_| {});
            assert_eq!(latency, hop - gcd(frame, hop), "{frame}/{hop}");
            for (i, &s) in out.iter().enumerate() {
                let expected = if i < latency { 0.0 } else { (i - latency + 1) as f32 };
                assert_eq!(s, expected, "{frame}/{hop} sample {i}");
            }
        }
    }

    #[test]
    fn latencies_match_the_models() {
        assert_eq!(FrameFifo::new(160, 256).latency_samples(), 224);
        assert_eq!(FrameFifo::new(480, 512).latency_samples(), 480);
        assert_eq!(FrameFifo::new(480, 480).latency_samples(), 0);
    }

    #[test]
    fn blocks_are_processed_in_place() {
        let (out, latency) = run(480, 512, 20, |b| b.iter_mut().for_each(|s| *s = -*s));
        for (i, &s) in out.iter().enumerate().skip(latency) {
            assert_eq!(s, -((i - latency + 1) as f32));
        }
    }

    #[test]
    fn pop_block_waits_for_a_full_hop() {
        let mut fifo = FrameFifo::new(160, 256);
        let mut block = [0.0; 256];
        fifo.push_input(&[1.0; 160]);
        assert!(!fifo.pop_block(&mut block));
        fifo.push_input(&[2.0; 160]);
        assert!(fifo.pop_block(&mut block));
        assert!(block[..160].iter().all(|&s| s == 1.0) && block[160..].iter().all(|&s| s == 2.0));
        assert!(!fifo.pop_block(&mut block));
    }

    #[test]
    #[should_panic]
    fn pop_output_refuses_unprocessed_blocks() {
        let mut fifo = FrameFifo::new(480, 960);
        let mut frame = [0.0; 480];
        fifo.push_input(&frame.clone());
        fifo.pop_output(&mut frame);
        fifo.push_input(&frame.clone());
        fifo.pop_output(&mut frame);
    }
}
