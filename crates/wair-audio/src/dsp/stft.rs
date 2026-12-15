//! Streaming STFT / inverse STFT (`Dsp/Stft.cs`).

use super::fft::RealFft;

/// Analysis and synthesis window of an [`Stft`] (periodic, the same shape on both sides).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StftWindow {
    /// sqrt(Hann): power-complementary at 50 % overlap.
    SqrtHann,
    /// Vorbis power-complementary window (DeepFilterNet's choice): sin(pi/2 sin^2(pi (n + 0.5) / W)).
    Vorbis,
}

/// Streaming STFT / inverse STFT (weighted overlap-add). Each [`analyze`](Self::analyze) call takes
/// [`hop`](Self::hop) new samples and returns the spectrum of the last [`window_size`](Self::window_size) samples
/// (windowed, zero-padded to the FFT size, unnormalized [`RealFft`] layout: [`bins`](Self::bins) interleaved re/im
/// pairs). Each [`synthesize`](Self::synthesize) call takes one spectrum and returns `hop` samples. The synthesis
/// window is divided by the overlap-added product of both windows, so an unmodified spectrum reconstructs the input
/// exactly, delayed by [`latency_samples`](Self::latency_samples) = window_size - hop. Analysis and synthesis states
/// are independent. No allocation per call; one caller at a time.
pub struct Stft {
    fft: RealFft,
    hop: usize,
    window_size: usize,
    analysis_window: Vec<f32>,
    synthesis_window: Vec<f32>,
    input: Vec<f32>,
    frame: Vec<f32>,
    overlap: Vec<f32>,
}

impl Stft {
    /// sqrt-Hann window as long as the FFT.
    pub fn new(fft_size: usize, hop: usize) -> Self {
        Self::with_window(fft_size, hop, StftWindow::SqrtHann, 0)
    }

    /// `fft_size`: even, half factors into 2, 3, 5. `hop`: samples per call, 1..=window_size. `window_size`: at most
    /// fft_size; 0 means fft_size. Panics on values out of range, or when window and hop do not overlap-add to a
    /// usable sum.
    pub fn with_window(fft_size: usize, hop: usize, window: StftWindow, window_size: usize) -> Self {
        let window_size = if window_size == 0 { fft_size } else { window_size };
        assert!((1..=fft_size).contains(&window_size), "window size must be 1..fft_size, got {window_size}");
        assert!((1..=window_size).contains(&hop), "hop must be 1..window_size, got {hop}");
        let fft = RealFft::new(fft_size);

        let pi = std::f64::consts::PI;
        let analysis_window: Vec<f32> = (0..window_size)
            .map(|n| {
                let hann = 0.5 - 0.5 * (2.0 * pi * n as f64 / window_size as f64).cos();
                let sine = (pi * (n as f64 + 0.5) / window_size as f64).sin();
                (match window {
                    StftWindow::SqrtHann => hann.sqrt(),
                    StftWindow::Vorbis => (0.5 * pi * sine * sine).sin(),
                }) as f32
            })
            .collect();

        // Output sample n of a frame is summed with the frames hop, 2 hop, ... away: divide by that window sum.
        let synthesis_window = (0..window_size)
            .map(|n| {
                let sum: f64 = (n % hop..window_size)
                    .step_by(hop)
                    .map(|j| analysis_window[j] as f64 * analysis_window[j] as f64)
                    .sum();
                assert!(sum > 1e-9, "window and hop do not overlap-add to a usable sum");
                (analysis_window[n] as f64 / sum) as f32
            })
            .collect();

        Self {
            fft,
            hop,
            window_size,
            analysis_window,
            synthesis_window,
            input: vec![0.0; window_size],
            frame: vec![0.0; fft_size],
            overlap: vec![0.0; window_size],
        }
    }

    pub fn hop(&self) -> usize {
        self.hop
    }

    pub fn window_size(&self) -> usize {
        self.window_size
    }

    /// Complex bins per spectrum (fft_size / 2 + 1); a spectrum slice holds 2 * bins floats.
    pub fn bins(&self) -> usize {
        self.fft.bins()
    }

    /// Input-to-output delay of an analysis + synthesis round trip, in samples.
    pub fn latency_samples(&self) -> usize {
        self.window_size - self.hop
    }

    /// Takes `hop` new samples and writes 2 * `bins` floats.
    pub fn analyze(&mut self, input: &[f32], spectrum: &mut [f32]) {
        assert_eq!(input.len(), self.hop, "analyze needs hop input samples");
        let keep = self.window_size - self.hop;
        self.input.copy_within(self.hop.., 0);
        self.input[keep..].copy_from_slice(input);
        for ((f, &x), &w) in self.frame.iter_mut().zip(&self.input).zip(&self.analysis_window) {
            *f = x * w;
        }
        self.frame[self.window_size..].fill(0.0);
        self.fft.forward(&self.frame, spectrum);
    }

    /// Takes 2 * `bins` floats and writes `hop` output samples.
    pub fn synthesize(&mut self, spectrum: &[f32], output: &mut [f32]) {
        assert_eq!(output.len(), self.hop, "synthesize writes hop output samples");
        self.fft.inverse(spectrum, &mut self.frame);
        for ((o, &f), &w) in self.overlap.iter_mut().zip(&self.frame).zip(&self.synthesis_window) {
            *o += f * w;
        }
        output.copy_from_slice(&self.overlap[..self.hop]);
        self.overlap.copy_within(self.hop.., 0);
        let tail = self.window_size - self.hop;
        self.overlap[tail..].fill(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(n: usize) -> Vec<f32> {
        (0..n)
            .map(|t| {
                let t = t as f64;
                (0.4 * (t * 0.031).sin() + 0.3 * (t * 0.277).cos() + 0.1 * (t * 1.9).sin()) as f32
            })
            .collect()
    }

    fn round_trip(fft_size: usize, hop: usize, window: StftWindow, window_size: usize) {
        let mut stft = Stft::with_window(fft_size, hop, window, window_size);
        let latency = stft.latency_samples();
        let x = signal(hop * 40);
        let mut spectrum = vec![0.0; 2 * stft.bins()];
        let mut out = vec![0.0; hop];
        let mut y = Vec::new();
        for block in x.chunks(hop) {
            stft.analyze(block, &mut spectrum);
            stft.synthesize(&spectrum, &mut out);
            y.extend_from_slice(&out);
        }
        // Exact after the first full window (the leading samples overlap-add with fewer frames).
        for n in stft.window_size()..y.len() {
            assert!(
                (y[n] - x[n - latency]).abs() < 1e-4,
                "{fft_size}/{hop}/{window:?}/{window_size} sample {n}: {} vs {}",
                y[n],
                x[n - latency]
            );
        }
    }

    #[test]
    fn unmodified_spectra_reconstruct_the_input() {
        round_trip(512, 256, StftWindow::SqrtHann, 0); // GTCRN
        round_trip(1024, 512, StftWindow::SqrtHann, 960); // NSNet2
        round_trip(960, 480, StftWindow::Vorbis, 0); // DPDFNet
        round_trip(960, 480, StftWindow::SqrtHann, 0); // residual filter
        round_trip(480, 120, StftWindow::SqrtHann, 0);
        round_trip(480, 160, StftWindow::Vorbis, 400);
    }

    #[test]
    fn latency_is_window_minus_hop() {
        assert_eq!(Stft::new(512, 256).latency_samples(), 256);
        assert_eq!(Stft::with_window(1024, 512, StftWindow::SqrtHann, 960).latency_samples(), 448);
        assert_eq!(Stft::new(960, 480).bins(), 481);
    }

    #[test]
    fn the_windows_are_power_complementary_at_half_overlap() {
        for window in [StftWindow::SqrtHann, StftWindow::Vorbis] {
            let stft = Stft::with_window(960, 480, window, 0);
            for n in 0..480 {
                let a = stft.analysis_window[n];
                let b = stft.analysis_window[n + 480];
                assert!((a * a + b * b - 1.0).abs() < 1e-5, "{window:?} {n}");
            }
        }
    }

    #[test]
    #[should_panic]
    fn a_hop_longer_than_the_window_is_refused() {
        let _ = Stft::with_window(512, 500, StftWindow::SqrtHann, 400);
    }
}
