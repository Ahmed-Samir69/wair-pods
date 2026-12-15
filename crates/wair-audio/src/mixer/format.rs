//! Stream formats and the per-sample maths of the mixer engine (`mixer.cpp`): reading samples,
//! folding channels, the output limiter.

/// `WAVE_FORMAT_PCM`, `WAVE_FORMAT_IEEE_FLOAT`, `WAVE_FORMAT_EXTENSIBLE`.
pub(crate) const TAG_PCM: u16 = 1;
pub(crate) const TAG_FLOAT: u16 = 3;
pub(crate) const TAG_EXTENSIBLE: u16 = 0xFFFE;
/// `sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX)`.
pub(crate) const EXTENSIBLE_EXTRA: u16 = 22;

/// Center and surround weight when folding channels: the engine's 0.7071, kept as is.
#[allow(clippy::approx_constant)]
pub(crate) const SIDE: f32 = 0.7071;

/// -1 dBFS: the limiter is transparent below it.
pub(crate) const CLIP_KNEE: f32 = 0.891;

// SPEAKER_* positions.
const FRONT_LEFT: u32 = 0x1;
const FRONT_RIGHT: u32 = 0x2;
const FRONT_CENTER: u32 = 0x4;
const BACK_LEFT: u32 = 0x10;
const BACK_RIGHT: u32 = 0x20;
const FRONT_LEFT_OF_CENTER: u32 = 0x40;
const FRONT_RIGHT_OF_CENTER: u32 = 0x80;
const BACK_CENTER: u32 = 0x100;
const SIDE_LEFT: u32 = 0x200;
const SIDE_RIGHT: u32 = 0x400;
const TOP_CENTER: u32 = 0x800;
const TOP_FRONT_LEFT: u32 = 0x1000;
const TOP_FRONT_CENTER: u32 = 0x2000;
const TOP_FRONT_RIGHT: u32 = 0x4000;
const TOP_BACK_LEFT: u32 = 0x8000;
const TOP_BACK_CENTER: u32 = 0x10000;
const TOP_BACK_RIGHT: u32 = 0x20000;

/// The extensible sub-format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubFormat {
    Pcm,
    Float,
    Other,
}

/// A `WAVEFORMATEX(TENSIBLE)`'s fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawFormat {
    pub tag: u16,
    pub channels: u16,
    pub rate: u32,
    pub bits: u16,
    pub block_align: u16,
    pub extra: u16,
    /// Sub-format and channel mask, when the extension is there.
    pub extensible: Option<(SubFormat, u32)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Format {
    pub channels: u32,
    pub rate: u32,
    /// SPEAKER_* positions, 0 = unknown.
    pub mask: u32,
    pub bits: u32,
    pub float: bool,
}

impl Format {
    /// Float32, or 16/32-bit integer PCM (24 bits in a 32-bit container reads as 32); `None` for
    /// anything else.
    pub fn parse(raw: &RawFormat) -> Option<Format> {
        let mut float = raw.tag == TAG_FLOAT;
        let mut pcm = raw.tag == TAG_PCM;
        let mut mask = 0;
        if raw.tag == TAG_EXTENSIBLE
            && raw.extra >= EXTENSIBLE_EXTRA
            && let Some((sub, m)) = raw.extensible
        {
            float = sub == SubFormat::Float;
            pcm = sub == SubFormat::Pcm;
            mask = m;
        }
        let f = Format { channels: raw.channels.into(), rate: raw.rate, mask, bits: raw.bits.into(), float };
        let ok = f.channels > 0
            && f.rate > 0
            && u32::from(raw.block_align) == f.channels * f.bits / 8
            && if float { f.bits == 32 } else { pcm && (f.bits == 16 || f.bits == 32) };
        ok.then_some(f)
    }

    /// Bytes per frame.
    pub fn block(&self) -> usize { (self.channels * self.bits / 8) as usize }
}

/// Sample `index` (interleaved) of `data` as float.
#[inline]
pub(crate) fn read_sample(data: &[u8], index: usize, format: &Format) -> f32 {
    if format.float {
        let b = &data[index * 4..index * 4 + 4];
        return f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    }
    if format.bits == 16 {
        let b = &data[index * 2..index * 2 + 2];
        return f32::from(i16::from_le_bytes([b[0], b[1]])) * (1.0 / 32768.0);
    }
    let b = &data[index * 4..index * 4 + 4];
    (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) * (1.0 / 2_147_483_648.0)) as f32
}

/// Weights (`out_channels` rows x `format.channels` columns): mono feeds the front pair;
/// anything else folds by speaker position (front 1, center and surround 0.707, LFE dropped).
pub(crate) fn mix_matrix(format: &Format, out_channels: u32) -> Vec<f32> {
    let input = format.channels as usize;
    let out = out_channels as usize;
    let mut matrix = vec![0.0f32; out * input];
    if input == out {
        for c in 0..input {
            matrix[c * input + c] = 1.0;
        }
        return matrix;
    }
    if input == 1 {
        for o in matrix.iter_mut().take(out.min(2)) {
            *o = 1.0;
        }
        return matrix;
    }
    const FRONT_L: u32 = FRONT_LEFT | FRONT_LEFT_OF_CENTER;
    const FRONT_R: u32 = FRONT_RIGHT | FRONT_RIGHT_OF_CENTER;
    const OTHER_L: u32 = BACK_LEFT | SIDE_LEFT | TOP_FRONT_LEFT | TOP_BACK_LEFT;
    const OTHER_R: u32 = BACK_RIGHT | SIDE_RIGHT | TOP_FRONT_RIGHT | TOP_BACK_RIGHT;
    const CENTER: u32 = FRONT_CENTER | BACK_CENTER | TOP_CENTER | TOP_FRONT_CENTER | TOP_BACK_CENTER;
    let mut left = vec![0.0f32; input];
    let mut right = vec![0.0f32; input];
    let mut mask = format.mask;
    for c in 0..input {
        // Lowest remaining position; 0 = unknown.
        let speaker = mask.isolate_lowest_one();
        mask &= mask.wrapping_sub(1);
        if speaker == 0 {
            let w = if c < 2 { 1.0 } else { SIDE };
            if c % 2 == 1 {
                right[c] = w;
            } else {
                left[c] = w;
            }
        } else if speaker & FRONT_L != 0 {
            left[c] = 1.0;
        } else if speaker & FRONT_R != 0 {
            right[c] = 1.0;
        } else if speaker & OTHER_L != 0 {
            left[c] = SIDE;
        } else if speaker & OTHER_R != 0 {
            right[c] = SIDE;
        } else if speaker & CENTER != 0 {
            left[c] = SIDE;
            right[c] = SIDE;
        }
    }
    for c in 0..input {
        if out == 1 {
            matrix[c] = 0.5 * (left[c] + right[c]);
        } else {
            matrix[c] = left[c];
            matrix[input + c] = right[c];
        }
    }
    matrix
}

/// Transparent below [`CLIP_KNEE`], then a tanh knee toward full scale.
#[inline]
pub(crate) fn soft_clip(x: f32) -> f32 {
    let magnitude = x.abs();
    if magnitude <= CLIP_KNEE {
        return x;
    }
    let y = CLIP_KNEE + (1.0 - CLIP_KNEE) * ((magnitude - CLIP_KNEE) / (1.0 - CLIP_KNEE)).tanh();
    y.copysign(x)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(tag: u16, channels: u16, rate: u32, bits: u16) -> RawFormat {
        RawFormat { tag, channels, rate, bits, block_align: channels * bits / 8, extra: 0, extensible: None }
    }

    #[test]
    fn formats_parse_like_the_engine() {
        assert_eq!(Format::parse(&raw(TAG_FLOAT, 2, 48_000, 32)).map(|f| f.float), Some(true));
        assert!(Format::parse(&raw(TAG_PCM, 1, 16_000, 16)).is_some());
        assert!(Format::parse(&raw(TAG_PCM, 2, 44_100, 24)).is_none());
        assert!(Format::parse(&raw(TAG_FLOAT, 2, 48_000, 16)).is_none());
        assert!(Format::parse(&raw(TAG_PCM, 0, 48_000, 16)).is_none());
        let mut bad_align = raw(TAG_PCM, 2, 48_000, 16);
        bad_align.block_align = 6;
        assert!(Format::parse(&bad_align).is_none());
        let mut ext = raw(TAG_EXTENSIBLE, 6, 48_000, 32);
        ext.extra = EXTENSIBLE_EXTRA;
        ext.extensible = Some((SubFormat::Pcm, 0x3F));
        let f = Format::parse(&ext).unwrap();
        assert!(!f.float);
        assert_eq!(f.mask, 0x3F);
        ext.extensible = Some((SubFormat::Other, 0x3));
        assert!(Format::parse(&ext).is_none());
        // Too short an extension: read as the plain tag, which is neither PCM nor float.
        ext.extra = 0;
        assert!(Format::parse(&ext).is_none());
    }

    #[test]
    fn samples_read_at_full_scale() {
        let float = Format { channels: 1, rate: 1, mask: 0, bits: 32, float: true };
        assert_eq!(read_sample(&0.25f32.to_le_bytes(), 0, &float), 0.25);
        let s16 = Format { bits: 16, float: false, ..float };
        let data: Vec<u8> = [i16::MIN, 16384].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert_eq!(read_sample(&data, 0, &s16), -1.0);
        assert_eq!(read_sample(&data, 1, &s16), 0.5);
        let s32 = Format { bits: 32, float: false, ..float };
        assert_eq!(read_sample(&(1i32 << 30).to_le_bytes(), 0, &s32), 0.5);
    }

    #[test]
    fn channels_fold_by_position() {
        let f = |channels, mask| Format { channels, rate: 48_000, mask, bits: 32, float: true };
        // Same count: identity.
        assert_eq!(mix_matrix(&f(2, 3), 2), [1.0, 0.0, 0.0, 1.0]);
        // Mono feeds the front pair only.
        assert_eq!(mix_matrix(&f(1, 0), 4), [1.0, 1.0, 0.0, 0.0]);
        // 5.1 (FL FR FC LFE BL BR) to stereo: LFE dropped, center and surround at SIDE.
        let m = mix_matrix(&f(6, 0x3F), 2);
        assert_eq!(&m[..6], [1.0, 0.0, SIDE, 0.0, SIDE, 0.0]);
        assert_eq!(&m[6..], [0.0, 1.0, SIDE, 0.0, 0.0, SIDE]);
        // Stereo to mono: the average.
        assert_eq!(mix_matrix(&f(2, 3), 1), [0.5, 0.5]);
        // Unknown positions: even channels left, odd right; beyond the first pair at SIDE.
        let m = mix_matrix(&f(4, 0), 2);
        assert_eq!(&m[..4], [1.0, 0.0, SIDE, 0.0]);
        assert_eq!(&m[4..], [0.0, 1.0, 0.0, SIDE]);
    }

    #[test]
    fn the_limiter_is_transparent_below_the_knee_and_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-CLIP_KNEE), -CLIP_KNEE);
        assert!(soft_clip(0.95) < 0.95 && soft_clip(0.95) > CLIP_KNEE);
        assert!(soft_clip(10.0) <= 1.0);
        assert!(soft_clip(-10.0) >= -1.0);
        assert!(soft_clip(2.0) > soft_clip(1.5));
    }
}
