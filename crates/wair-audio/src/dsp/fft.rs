//! Real FFT (`Dsp/Fft.cs`).

const SIN60: f32 = 0.866_025_4;
const COS72: f32 = 0.309_017;
const COS144: f32 = -0.809_017;
const SIN72: f32 = 0.951_056_5;
const SIN144: f32 = 0.587_785_24;

/// Real FFT of an even size whose half factors into 2, 3 and 5 (e.g. 960, 1024, 512, 480): a mixed-radix Stockham
/// complex FFT of size/2 (radix 4, 2, 3, 5) plus the usual split step for real input.
///
/// Spectrum layout: [`bins`](Self::bins) = size/2 + 1 complex bins, interleaved (re, im), so size + 2 floats.
/// [`forward`](Self::forward) is unnormalized (X\[k\] = sum x\[n\] e^(-2 pi i k n / N)); [`inverse`](Self::inverse)
/// scales by 1/N, so inverse(forward(x)) == x. The imaginary parts of bin 0 and bin N/2 are ignored by `inverse`.
/// No allocation per call; one caller at a time (holds scratch buffers).
pub struct RealFft {
    size: usize,
    half: usize,
    radix: Vec<usize>,
    twiddle_offset: Vec<usize>,
    twiddles: Vec<f32>,
    split: Vec<f32>,
    buffer_a: Vec<f32>,
    buffer_b: Vec<f32>,
}

impl RealFft {
    /// Panics when `size` is odd, below 2, or its half does not factor into 2, 3 and 5.
    pub fn new(size: usize) -> Self {
        assert!(size >= 2 && size.is_multiple_of(2), "FFT size must be even and at least 2, got {size}");
        let half = size / 2;

        let mut radix = Vec::new();
        let mut rest = half;
        for p in [4, 2, 3, 5] {
            while rest.is_multiple_of(p) {
                radix.push(p);
                rest /= p;
            }
        }
        assert!(rest == 1, "FFT size / 2 must factor into 2, 3 and 5, got {size}");

        // Stage twiddles: for stage length len and radix p (m = len / p), w^(r * j) with w = e^(-2 pi i / len),
        // stored per j as r = 1..p-1, interleaved (re, im).
        let mut twiddle_offset = vec![0; radix.len()];
        let mut count = 0;
        let mut len = half;
        for (stage, &p) in radix.iter().enumerate() {
            twiddle_offset[stage] = count;
            count += 2 * (len - len / p);
            len /= p;
        }
        let mut twiddles = Vec::with_capacity(count);
        len = half;
        for &p in &radix {
            let m = len / p;
            for j in 0..m {
                for r in 1..p {
                    let angle = -2.0 * std::f64::consts::PI * (r * j) as f64 / len as f64;
                    twiddles.push(angle.cos() as f32);
                    twiddles.push(angle.sin() as f32);
                }
            }
            len = m;
        }

        // Split step twiddles e^(-2 pi i k / N), k = 0..N/2-1.
        let mut split = vec![0.0; 2 * half];
        for k in 0..half {
            let angle = -2.0 * std::f64::consts::PI * k as f64 / size as f64;
            split[2 * k] = angle.cos() as f32;
            split[2 * k + 1] = angle.sin() as f32;
        }
        Self {
            size,
            half,
            radix,
            twiddle_offset,
            twiddles,
            split,
            buffer_a: vec![0.0; 2 * half],
            buffer_b: vec![0.0; 2 * half],
        }
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Complex bins of a spectrum: size / 2 + 1.
    pub fn bins(&self) -> usize {
        self.half + 1
    }

    /// Transforms `size` samples into `bins` interleaved complex bins (`size + 2` floats).
    pub fn forward(&mut self, input: &[f32], spectrum: &mut [f32]) {
        assert!(
            input.len() == self.size && spectrum.len() == self.size + 2,
            "forward needs size input samples and size + 2 spectrum floats"
        );
        let h = self.half;
        // z[k] = x[2k] + i x[2k+1] is exactly the interleaved input.
        self.buffer_a.copy_from_slice(input);
        let z = transform(
            &self.radix,
            &self.twiddle_offset,
            &self.twiddles,
            h,
            &mut self.buffer_a,
            &mut self.buffer_b,
        );
        let w = &self.split;
        let s = spectrum;
        s[0] = z[0] + z[1];
        s[1] = 0.0;
        s[2 * h] = z[0] - z[1];
        s[2 * h + 1] = 0.0;
        for k in 1..h {
            let (zr, zi) = (z[2 * k], z[2 * k + 1]);
            let (cr, ci) = (z[2 * (h - k)], -z[2 * (h - k) + 1]);
            // Fe = (Z[k] + conj Z[h-k]) / 2, Fo = (Z[k] - conj Z[h-k]) / 2i, X = Fe + w Fo.
            let (er, ei) = (0.5 * (zr + cr), 0.5 * (zi + ci));
            let (or, oi) = (0.5 * (zi - ci), -0.5 * (zr - cr));
            let (wr, wi) = (w[2 * k], w[2 * k + 1]);
            s[2 * k] = er + wr * or - wi * oi;
            s[2 * k + 1] = ei + wr * oi + wi * or;
        }
    }

    /// Transforms `bins` interleaved complex bins back into `size` samples (scaled by 1/N).
    pub fn inverse(&mut self, spectrum: &[f32], output: &mut [f32]) {
        assert!(
            output.len() == self.size && spectrum.len() == self.size + 2,
            "inverse needs size + 2 spectrum floats and size output samples"
        );
        let h = self.half;
        let s = spectrum;
        let w = &self.split;
        let a = &mut self.buffer_a;
        // Z[k] = Fe + i Fo with Fe = (X[k] + conj X[h-k]) / 2, Fo = conj(w) (X[k] - conj X[h-k]) / 2.
        // The inverse complex FFT runs as conj(FFT(conj Z)), so conj Z is stored here. Bins 0 and N/2 are real.
        a[0] = 0.5 * (s[0] + s[2 * h]);
        a[1] = -0.5 * (s[0] - s[2 * h]);
        for k in 1..h {
            let (xr, xi) = (s[2 * k], s[2 * k + 1]);
            let (cr, ci) = (s[2 * (h - k)], -s[2 * (h - k) + 1]);
            let (er, ei) = (0.5 * (xr + cr), 0.5 * (xi + ci));
            let (dr, di) = (0.5 * (xr - cr), 0.5 * (xi - ci));
            let (wr, wi) = (w[2 * k], -w[2 * k + 1]);
            let (or, oi) = (wr * dr - wi * di, wr * di + wi * dr);
            a[2 * k] = er - oi;
            a[2 * k + 1] = -(ei + or);
        }
        let z = transform(
            &self.radix,
            &self.twiddle_offset,
            &self.twiddles,
            h,
            &mut self.buffer_a,
            &mut self.buffer_b,
        );
        let scale = 1.0 / h as f32;
        for k in 0..h {
            output[2 * k] = z[2 * k] * scale;
            output[2 * k + 1] = -z[2 * k + 1] * scale;
        }
    }
}

/// Forward complex FFT of size `half` on x (interleaved), using y as scratch; returns the buffer holding the result.
fn transform<'a>(
    radix: &[usize],
    twiddle_offset: &[usize],
    twiddles: &[f32],
    half: usize,
    mut x: &'a mut [f32],
    mut y: &'a mut [f32],
) -> &'a [f32] {
    let mut len = half;
    let mut stride = 1;
    for (stage, &p) in radix.iter().enumerate() {
        let m = len / p;
        let tw = &twiddles[twiddle_offset[stage]..];
        match p {
            4 => radix4(x, y, stride, m, tw),
            2 => radix2(x, y, stride, m, tw),
            3 => radix3(x, y, stride, m, tw),
            _ => radix5(x, y, stride, m, tw),
        }
        std::mem::swap(&mut x, &mut y);
        len = m;
        stride *= p;
    }
    x
}

// Stockham stage: inputs x[q + s (j + k m)], outputs y[q + s (p j + r)] = DFT_p(inputs)[r] * w^(r j).

fn radix2(x: &[f32], y: &mut [f32], s: usize, m: usize, tw: &[f32]) {
    let sm = s * m;
    for j in 0..m {
        let (w1r, w1i) = (tw[2 * j], tw[2 * j + 1]);
        let i0 = 2 * s * j;
        let o0 = 2 * s * 2 * j;
        for q in 0..s {
            let a = i0 + 2 * q;
            let o = o0 + 2 * q;
            let (a0r, a0i) = (x[a], x[a + 1]);
            let (a1r, a1i) = (x[a + 2 * sm], x[a + 2 * sm + 1]);
            y[o] = a0r + a1r;
            y[o + 1] = a0i + a1i;
            let (dr, di) = (a0r - a1r, a0i - a1i);
            y[o + 2 * s] = dr * w1r - di * w1i;
            y[o + 2 * s + 1] = dr * w1i + di * w1r;
        }
    }
}

fn radix3(x: &[f32], y: &mut [f32], s: usize, m: usize, tw: &[f32]) {
    let sm = s * m;
    for j in 0..m {
        let (w1r, w1i) = (tw[4 * j], tw[4 * j + 1]);
        let (w2r, w2i) = (tw[4 * j + 2], tw[4 * j + 3]);
        let i0 = 2 * s * j;
        let o0 = 2 * s * 3 * j;
        for q in 0..s {
            let a = i0 + 2 * q;
            let o = o0 + 2 * q;
            let (a0r, a0i) = (x[a], x[a + 1]);
            let (a1r, a1i) = (x[a + 2 * sm], x[a + 2 * sm + 1]);
            let (a2r, a2i) = (x[a + 4 * sm], x[a + 4 * sm + 1]);
            let (t1r, t1i) = (a1r + a2r, a1i + a2i);
            let (t2r, t2i) = (a1r - a2r, a1i - a2i);
            let (m1r, m1i) = (a0r - 0.5 * t1r, a0i - 0.5 * t1i);
            let (m2r, m2i) = (SIN60 * t2i, -SIN60 * t2r);
            y[o] = a0r + t1r;
            y[o + 1] = a0i + t1i;
            let (y1r, y1i) = (m1r + m2r, m1i + m2i);
            let (y2r, y2i) = (m1r - m2r, m1i - m2i);
            y[o + 2 * s] = y1r * w1r - y1i * w1i;
            y[o + 2 * s + 1] = y1r * w1i + y1i * w1r;
            y[o + 4 * s] = y2r * w2r - y2i * w2i;
            y[o + 4 * s + 1] = y2r * w2i + y2i * w2r;
        }
    }
}

fn radix4(x: &[f32], y: &mut [f32], s: usize, m: usize, tw: &[f32]) {
    let sm = s * m;
    for j in 0..m {
        let (w1r, w1i) = (tw[6 * j], tw[6 * j + 1]);
        let (w2r, w2i) = (tw[6 * j + 2], tw[6 * j + 3]);
        let (w3r, w3i) = (tw[6 * j + 4], tw[6 * j + 5]);
        let i0 = 2 * s * j;
        let o0 = 2 * s * 4 * j;
        for q in 0..s {
            let a = i0 + 2 * q;
            let o = o0 + 2 * q;
            let (a0r, a0i) = (x[a], x[a + 1]);
            let (a1r, a1i) = (x[a + 2 * sm], x[a + 2 * sm + 1]);
            let (a2r, a2i) = (x[a + 4 * sm], x[a + 4 * sm + 1]);
            let (a3r, a3i) = (x[a + 6 * sm], x[a + 6 * sm + 1]);
            let (t0r, t0i) = (a0r + a2r, a0i + a2i);
            let (t1r, t1i) = (a0r - a2r, a0i - a2i);
            let (t2r, t2i) = (a1r + a3r, a1i + a3i);
            let (t3r, t3i) = (a1i - a3i, a3r - a1r); // (a1 - a3) * -i
            y[o] = t0r + t2r;
            y[o + 1] = t0i + t2i;
            let (y1r, y1i) = (t1r + t3r, t1i + t3i);
            let (y2r, y2i) = (t0r - t2r, t0i - t2i);
            let (y3r, y3i) = (t1r - t3r, t1i - t3i);
            y[o + 2 * s] = y1r * w1r - y1i * w1i;
            y[o + 2 * s + 1] = y1r * w1i + y1i * w1r;
            y[o + 4 * s] = y2r * w2r - y2i * w2i;
            y[o + 4 * s + 1] = y2r * w2i + y2i * w2r;
            y[o + 6 * s] = y3r * w3r - y3i * w3i;
            y[o + 6 * s + 1] = y3r * w3i + y3i * w3r;
        }
    }
}

fn radix5(x: &[f32], y: &mut [f32], s: usize, m: usize, tw: &[f32]) {
    let sm = s * m;
    for j in 0..m {
        let w = &tw[8 * j..8 * j + 8];
        let i0 = 2 * s * j;
        let o0 = 2 * s * 5 * j;
        for q in 0..s {
            let a = i0 + 2 * q;
            let o = o0 + 2 * q;
            let (a0r, a0i) = (x[a], x[a + 1]);
            let (a1r, a1i) = (x[a + 2 * sm], x[a + 2 * sm + 1]);
            let (a2r, a2i) = (x[a + 4 * sm], x[a + 4 * sm + 1]);
            let (a3r, a3i) = (x[a + 6 * sm], x[a + 6 * sm + 1]);
            let (a4r, a4i) = (x[a + 8 * sm], x[a + 8 * sm + 1]);
            let (t1r, t1i) = (a1r + a4r, a1i + a4i);
            let (t2r, t2i) = (a2r + a3r, a2i + a3i);
            let (t3r, t3i) = (a1r - a4r, a1i - a4i);
            let (t4r, t4i) = (a2r - a3r, a2i - a3i);
            let (m1r, m1i) = (a0r + COS72 * t1r + COS144 * t2r, a0i + COS72 * t1i + COS144 * t2i);
            let (m2r, m2i) = (a0r + COS144 * t1r + COS72 * t2r, a0i + COS144 * t1i + COS72 * t2i);
            // n = -i (u): (ur, ui) -> (ui, -ur)
            let (u1r, u1i) = (SIN72 * t3r + SIN144 * t4r, SIN72 * t3i + SIN144 * t4i);
            let (u2r, u2i) = (SIN144 * t3r - SIN72 * t4r, SIN144 * t3i - SIN72 * t4i);
            let (n1r, n1i) = (u1i, -u1r);
            let (n2r, n2i) = (u2i, -u2r);
            y[o] = a0r + t1r + t2r;
            y[o + 1] = a0i + t1i + t2i;
            let (y1r, y1i) = (m1r + n1r, m1i + n1i);
            let (y2r, y2i) = (m2r + n2r, m2i + n2i);
            let (y3r, y3i) = (m2r - n2r, m2i - n2i);
            let (y4r, y4i) = (m1r - n1r, m1i - n1i);
            y[o + 2 * s] = y1r * w[0] - y1i * w[1];
            y[o + 2 * s + 1] = y1r * w[1] + y1i * w[0];
            y[o + 4 * s] = y2r * w[2] - y2i * w[3];
            y[o + 4 * s + 1] = y2r * w[3] + y2i * w[2];
            y[o + 6 * s] = y3r * w[4] - y3i * w[5];
            y[o + 6 * s + 1] = y3r * w[5] + y3i * w[4];
            y[o + 8 * s] = y4r * w[6] - y4i * w[7];
            y[o + 8 * s + 1] = y4r * w[7] + y4i * w[6];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random samples in -1..1.
    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..n)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32) * 2.0 - 1.0
            })
            .collect()
    }

    fn naive_dft(x: &[f32]) -> Vec<f64> {
        let n = x.len();
        let mut out = vec![0.0; n + 2];
        for k in 0..=n / 2 {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (t, &v) in x.iter().enumerate() {
                let angle = -2.0 * std::f64::consts::PI * ((k * t) % n) as f64 / n as f64;
                re += v as f64 * angle.cos();
                im += v as f64 * angle.sin();
            }
            out[2 * k] = re;
            out[2 * k + 1] = im;
        }
        out
    }

    const SIZES: [usize; 14] = [2, 4, 6, 8, 10, 16, 30, 60, 120, 256, 480, 512, 960, 1024];

    #[test]
    fn forward_matches_a_naive_dft() {
        for (i, &n) in SIZES.iter().enumerate() {
            let x = noise(n, i as u32 + 1);
            let mut fft = RealFft::new(n);
            assert_eq!(fft.bins(), n / 2 + 1);
            let mut spectrum = vec![0.0; n + 2];
            fft.forward(&x, &mut spectrum);
            let expected = naive_dft(&x);
            let tolerance = 1e-5 * n as f64 + 1e-4;
            for (k, (&got, &want)) in spectrum.iter().zip(&expected).enumerate() {
                assert!((got as f64 - want).abs() < tolerance, "size {n} float {k}: {got} vs {want}");
            }
        }
    }

    #[test]
    fn inverse_round_trips() {
        for (i, &n) in SIZES.iter().enumerate() {
            let x = noise(n, 100 + i as u32);
            let mut fft = RealFft::new(n);
            let mut spectrum = vec![0.0; n + 2];
            let mut y = vec![0.0; n];
            fft.forward(&x, &mut spectrum);
            fft.inverse(&spectrum, &mut y);
            for (a, b) in x.iter().zip(&y) {
                assert!((a - b).abs() < 1e-5, "size {n}: {a} vs {b}");
            }
            // The scratch buffers carry nothing over: a second run gives the same result.
            fft.forward(&x, &mut spectrum);
            fft.inverse(&spectrum, &mut y);
            assert!(x.iter().zip(&y).all(|(a, b)| (a - b).abs() < 1e-5));
        }
    }

    #[test]
    fn inverse_ignores_the_imaginary_parts_of_dc_and_nyquist() {
        let n = 480;
        let x = noise(n, 7);
        let mut fft = RealFft::new(n);
        let mut spectrum = vec![0.0; n + 2];
        fft.forward(&x, &mut spectrum);
        spectrum[1] = 5.0;
        spectrum[n + 1] = -3.0;
        let mut y = vec![0.0; n];
        fft.inverse(&spectrum, &mut y);
        assert!(x.iter().zip(&y).all(|(a, b)| (a - b).abs() < 1e-5));
    }

    #[test]
    fn a_cosine_lands_in_its_bin() {
        let n = 960;
        let x: Vec<f32> =
            (0..n).map(|t| (2.0 * std::f64::consts::PI * 20.0 * t as f64 / n as f64).cos() as f32).collect();
        let mut fft = RealFft::new(n);
        let mut s = vec![0.0; n + 2];
        fft.forward(&x, &mut s);
        for k in 0..=n / 2 {
            let magnitude = (s[2 * k] * s[2 * k] + s[2 * k + 1] * s[2 * k + 1]).sqrt();
            let expected = if k == 20 { n as f32 / 2.0 } else { 0.0 };
            assert!((magnitude - expected).abs() < 1e-2, "bin {k}: {magnitude}");
        }
    }

    #[test]
    #[should_panic]
    fn a_size_with_a_factor_of_seven_is_refused() {
        let _ = RealFft::new(14);
    }

    #[test]
    #[should_panic]
    fn an_odd_size_is_refused() {
        let _ = RealFft::new(9);
    }
}
