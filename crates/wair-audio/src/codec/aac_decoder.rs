//! FFmpeg audio decoder and encoder with their resamplers (`AacDecoder.cs`).

use std::ffi::{CString, c_int, c_void};
use std::ptr::null_mut;

use super::ffmpeg::{self, Ffmpeg, field, set_field};

const MAX_UNIT_LENGTH: usize = 1024;

/// ER AAC-ELD (AOT 39), 48 kHz index, mono, 480-sample frames.
const STEREO_MIC_CONFIG: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];

/// FFmpeg audio decoder ("aac" for AAC-ELD, "sbc" for mSBC), or raw s16 PCM, plus the resampler to
/// mono 48 kHz float (-1..1 full scale, not clipped). One caller at a time (the mic thread).
/// Constructors fail when FFmpeg is missing or rejects the config.
pub struct FfmpegDecoder {
    api: &'static Ffmpeg,
    /// The unit with FFmpeg's padding after it.
    unit: Box<[u8; MAX_UNIT_LENGTH + ffmpeg::PADDING_SIZE]>,
    /// Rate the decoded frames are resampled from.
    stream_rate: c_int,
    context: *mut u8,
    packet: *mut u8,
    frame: *mut u8,
    resampler: *mut c_void,
}

// SAFETY: the FFmpeg objects are owned by this value alone and used by one caller at a time.
unsafe impl Send for FfmpegDecoder {}

impl FfmpegDecoder {
    /// `config`: codec extradata (the AAC AudioSpecificConfig), empty for none. `context_rate`: sample
    /// rate set on the codec context before open, 0 for none. `stream_rate`: rate of the decoded
    /// frames, which may differ from what the config declares.
    pub fn new(codec: &str, config: &[u8], context_rate: i32, stream_rate: i32) -> Result<Self, String> {
        let mut d = Self::empty(ffmpeg::api()?, stream_rate);
        let api = d.api;
        let name = CString::new(codec).map_err(|e| e.to_string())?;
        // SAFETY: FFmpeg calls on objects this decoder owns, fields at the 7.1 ABI's offsets; on an
        // error, drop frees what was allocated.
        unsafe {
            (api.av_log_set_level)(ffmpeg::LOG_LEVEL_ERROR);
            let decoder = (api.avcodec_find_decoder_by_name)(name.as_ptr());
            if decoder.is_null() || {
                d.context = (api.avcodec_alloc_context3)(decoder);
                d.context.is_null()
            } {
                return Err(format!("The FFmpeg {codec} decoder is not available."));
            }
            if !config.is_empty() {
                // Freed by avcodec_free_context.
                let extradata = (api.av_mallocz)(config.len() + ffmpeg::PADDING_SIZE).cast::<u8>();
                if extradata.is_null() {
                    return Err("FFmpeg could not allocate the decoder config.".into());
                }
                std::ptr::copy_nonoverlapping(config.as_ptr(), extradata, config.len());
                set_field(d.context, ffmpeg::CONTEXT_EXTRADATA, extradata);
                set_field(d.context, ffmpeg::CONTEXT_EXTRADATA_SIZE, config.len() as c_int);
            }
            // FFmpeg 7.1 needs the rate set before open for ELD, despite the ASC.
            if context_rate > 0 {
                set_field(d.context, ffmpeg::CONTEXT_SAMPLE_RATE, context_rate);
            }
            if (api.avcodec_open2)(d.context, decoder, null_mut()) < 0 || {
                d.packet = (api.av_packet_alloc)();
                d.packet.is_null()
            } || {
                d.frame = (api.av_frame_alloc)();
                d.frame.is_null()
            } {
                return Err(format!("FFmpeg could not open the {codec} decoder."));
            }
        }
        Ok(d)
    }

    /// Raw mono s16le PCM at `pcm_rate`: only resampled.
    pub fn pcm(pcm_rate: i32) -> Result<Self, String> {
        let mut d = Self::empty(ffmpeg::api()?, pcm_rate);
        let mono = d.api.mono();
        if !d.create_resampler(mono.0.as_ptr(), ffmpeg::SAMPLE_FORMAT_S16) {
            return Err("FFmpeg could not create the PCM resampler.".into());
        }
        Ok(d)
    }

    /// The AirPods' 0x58 stereo mic stream: the ASC declares 48 kHz, but 480-sample frames come at
    /// 64 kHz.
    pub fn stereo_mic() -> Result<Self, String> {
        Self::new("aac", &STEREO_MIC_CONFIG, ffmpeg::OUTPUT_RATE, 64_000)
    }

    fn empty(api: &'static Ffmpeg, stream_rate: c_int) -> Self {
        Self {
            api,
            unit: Box::new([0; MAX_UNIT_LENGTH + ffmpeg::PADDING_SIZE]),
            stream_rate,
            context: null_mut(),
            packet: null_mut(),
            frame: null_mut(),
            resampler: null_mut(),
        }
    }

    /// Decodes one unit (1..1024 bytes; raw PCM: even length) and appends the resampled samples to
    /// `output`. Returns the sample count, or -1 when FFmpeg rejected the unit (the decoder stays
    /// usable).
    pub fn decode(&mut self, unit: &[u8], output: &mut [f32]) -> i32 {
        if unit.len() > MAX_UNIT_LENGTH {
            return -1;
        }
        self.unit[..unit.len()].copy_from_slice(unit);
        self.unit[unit.len()..unit.len() + ffmpeg::PADDING_SIZE].fill(0);
        let api = self.api;
        let capacity = output.len().min(c_int::MAX as usize) as c_int;
        let start = output.as_mut_ptr().cast::<u8>();
        // SAFETY: the output pointer and counts stay within `output`; FFmpeg objects owned here.
        unsafe {
            if self.context.is_null() {
                let destination = start;
                let source = self.unit.as_ptr();
                return (api.swr_convert)(self.resampler, &destination, capacity, &source, (unit.len() / 2) as c_int);
            }
            set_field(self.packet, ffmpeg::PACKET_DATA, self.unit.as_mut_ptr());
            set_field(self.packet, ffmpeg::PACKET_SIZE, unit.len() as c_int);
            if (api.avcodec_send_packet)(self.context, self.packet) < 0 {
                return -1;
            }
            let mut total: c_int = 0;
            loop {
                // receive_frame unrefs the previous frame itself.
                let result = (api.avcodec_receive_frame)(self.context, self.frame);
                if result == ffmpeg::ERROR_AGAIN {
                    return total;
                }
                if result < 0
                    || (self.resampler.is_null()
                        && !self.create_resampler(self.frame.add(ffmpeg::FRAME_CHANNEL_LAYOUT), field(self.frame, ffmpeg::FRAME_FORMAT)))
                {
                    return -1;
                }
                let destination = start.add(total as usize * size_of::<f32>());
                let converted = (api.swr_convert)(
                    self.resampler,
                    &destination,
                    capacity - total,
                    field::<*const *const u8>(self.frame, ffmpeg::FRAME_EXTENDED_DATA),
                    field(self.frame, ffmpeg::FRAME_SAMPLES),
                );
                if converted < 0 {
                    return -1;
                }
                total += converted;
            }
        }
    }

    /// Drops decoder state (call after a gap in the stream).
    pub fn flush(&mut self) {
        if !self.context.is_null() {
            // SAFETY: an open context owned here.
            unsafe { (self.api.avcodec_flush_buffers)(self.context) };
        }
    }

    /// Configured once, from the first decoded frame's layout and format (or the raw PCM input).
    fn create_resampler(&mut self, in_layout: *const u8, in_format: c_int) -> bool {
        let mono = self.api.mono();
        // SAFETY: both layouts are valid AVChannelLayouts.
        self.resampler = unsafe {
            self.api.resampler(mono.0.as_ptr(), ffmpeg::SAMPLE_FORMAT_FLOAT, ffmpeg::OUTPUT_RATE, in_layout, in_format, self.stream_rate)
        };
        !self.resampler.is_null()
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        let api = self.api;
        // SAFETY: each free takes null and nulls the pointer.
        unsafe {
            (api.swr_free)(&mut self.resampler);
            (api.av_frame_free)(&mut self.frame);
            (api.av_packet_free)(&mut self.packet);
            (api.avcodec_free_context)(&mut self.context);
        }
    }
}

/// Resampled samples not yet encoded or taken: a few frames.
const QUEUE_SAMPLES: usize = 4096;

/// Mono 48 kHz float (-1..1) resampled to an FFmpeg audio encoder's rate and encoded ("sbc" with
/// msbc=1 for mSBC), or only resampled to raw s16le PCM. One caller at a time. Constructors fail
/// when FFmpeg is missing or rejects the config.
pub struct FfmpegEncoder {
    api: &'static Ffmpeg,
    /// Samples per encoder frame; 0 for raw PCM.
    frame_samples: usize,
    queue: Box<[i16; QUEUE_SAMPLES]>,
    queued: usize,
    context: *mut u8,
    packet: *mut u8,
    frame: *mut u8,
    resampler: *mut c_void,
}

// SAFETY: the FFmpeg objects are owned by this value alone and used by one caller at a time.
unsafe impl Send for FfmpegEncoder {}

impl FfmpegEncoder {
    /// `options`: encoder options for avcodec_open2. `frame_samples`: samples per frame the opened
    /// encoder must take (checked).
    pub fn new(codec: &str, options: &[(&str, &str)], rate: i32, frame_samples: usize) -> Result<Self, String> {
        let mut e = Self::empty(ffmpeg::api()?, frame_samples);
        let api = e.api;
        let mut dictionary: *mut c_void = null_mut();
        let result = e.open(codec, options, rate, &mut dictionary);
        // SAFETY: the dictionary is null or one av_dict_set made.
        unsafe { (api.av_dict_free)(&mut dictionary) };
        result.map(|()| e)
    }

    fn open(&mut self, codec: &str, options: &[(&str, &str)], rate: i32, dictionary: &mut *mut c_void) -> Result<(), String> {
        let api = self.api;
        let c = |s: &str| CString::new(s).map_err(|e| e.to_string());
        let name = c(codec)?;
        // SAFETY: FFmpeg calls on objects this encoder owns, fields at the 7.1 ABI's offsets; on an
        // error, drop frees what was allocated.
        unsafe {
            (api.av_log_set_level)(ffmpeg::LOG_LEVEL_ERROR);
            let encoder = (api.avcodec_find_encoder_by_name)(name.as_ptr());
            if encoder.is_null() || {
                self.context = (api.avcodec_alloc_context3)(encoder);
                self.context.is_null()
            } {
                return Err(format!("The FFmpeg {codec} encoder is not available."));
            }
            set_field(self.context, ffmpeg::CONTEXT_TIME_BASE, 1 as c_int);
            set_field(self.context, ffmpeg::CONTEXT_TIME_BASE + size_of::<c_int>(), rate);
            set_field(self.context, ffmpeg::CONTEXT_SAMPLE_RATE, rate);
            set_field(self.context, ffmpeg::CONTEXT_SAMPLE_FORMAT, ffmpeg::SAMPLE_FORMAT_S16);
            // The context's layout starts unspecified: nothing to uninit.
            (api.av_channel_layout_default)(self.context.add(ffmpeg::CONTEXT_CHANNEL_LAYOUT), 1);
            for (key, value) in options {
                let (k, v) = (c(key)?, c(value)?);
                if (api.av_dict_set)(dictionary, k.as_ptr(), v.as_ptr(), 0) < 0 {
                    return Err("FFmpeg could not allocate the encoder options.".into());
                }
            }
            if (api.avcodec_open2)(self.context, encoder, dictionary) < 0
                || field::<c_int>(self.context, ffmpeg::CONTEXT_FRAME_SIZE) as usize != self.frame_samples
                || {
                    self.packet = (api.av_packet_alloc)();
                    self.packet.is_null()
                }
                || {
                    self.frame = (api.av_frame_alloc)();
                    self.frame.is_null()
                }
            {
                return Err(format!("FFmpeg could not open the {codec} encoder."));
            }
            set_field(self.frame, ffmpeg::FRAME_SAMPLES, self.frame_samples as c_int);
            set_field(self.frame, ffmpeg::FRAME_FORMAT, ffmpeg::SAMPLE_FORMAT_S16);
            (api.av_channel_layout_default)(self.frame.add(ffmpeg::FRAME_CHANNEL_LAYOUT), 1);
            if (api.av_frame_get_buffer)(self.frame, 0) < 0 || !self.create_resampler(rate) {
                return Err(format!("FFmpeg could not set up the {codec} encoder's buffers."));
            }
        }
        Ok(())
    }

    /// Raw mono s16le PCM at `pcm_rate`: only resampled.
    pub fn pcm(pcm_rate: i32) -> Result<Self, String> {
        let mut e = Self::empty(ffmpeg::api()?, 0);
        if !e.create_resampler(pcm_rate) {
            return Err("FFmpeg could not create the PCM resampler.".into());
        }
        Ok(e)
    }

    fn empty(api: &'static Ffmpeg, frame_samples: usize) -> Self {
        Self {
            api,
            frame_samples,
            queue: Box::new([0; QUEUE_SAMPLES]),
            queued: 0,
            context: null_mut(),
            packet: null_mut(),
            frame: null_mut(),
            resampler: null_mut(),
        }
    }

    /// Resamples and queues mono 48 kHz samples for [`Self::next`]; false when the resampler failed.
    pub fn push(&mut self, pcm: &[f32]) -> bool {
        // SAFETY: the destination count is the queue's free room; the source is `pcm`.
        let converted = unsafe {
            let destination = self.queue.as_mut_ptr().add(self.queued).cast::<u8>();
            let source = pcm.as_ptr().cast::<u8>();
            (self.api.swr_convert)(self.resampler, &destination, (QUEUE_SAMPLES - self.queued) as c_int, &source, pcm.len() as c_int)
        };
        if converted < 0 {
            return false;
        }
        self.queued += converted as usize;
        true
    }

    /// One encoded packet into `output` (raw PCM: the queued samples as s16le, as many as fit).
    /// Returns its length, 0 when no whole frame is queued, or -1 on an encoder error.
    pub fn next(&mut self, output: &mut [u8]) -> i32 {
        let api = self.api;
        if self.context.is_null() {
            let samples = self.queued.min(output.len() / 2);
            for (o, s) in output.as_chunks_mut::<2>().0.iter_mut().zip(&self.queue[..samples]) {
                o.copy_from_slice(&s.to_le_bytes());
            }
            self.dequeue(samples);
            return (samples * 2) as i32;
        }
        // SAFETY: FFmpeg objects owned here; copies stay within the packet, the frame's buffer
        // (frame_samples s16) and `output`.
        unsafe {
            loop {
                let result = (api.avcodec_receive_packet)(self.context, self.packet);
                if result == 0 {
                    let size = field::<c_int>(self.packet, ffmpeg::PACKET_SIZE) as usize;
                    let fits = size <= output.len();
                    if fits {
                        std::ptr::copy_nonoverlapping(field::<*const u8>(self.packet, ffmpeg::PACKET_DATA), output.as_mut_ptr(), size);
                    }
                    (api.av_packet_unref)(self.packet);
                    return if fits { size as i32 } else { -1 };
                }
                if result != ffmpeg::ERROR_AGAIN {
                    return -1;
                }
                if self.queued < self.frame_samples {
                    return 0;
                }
                if (api.av_frame_make_writable)(self.frame) < 0 {
                    return -1;
                }
                let data = field::<*mut i16>(self.frame, ffmpeg::FRAME_DATA);
                std::ptr::copy_nonoverlapping(self.queue.as_ptr(), data, self.frame_samples);
                self.dequeue(self.frame_samples);
                if (api.avcodec_send_frame)(self.context, self.frame) < 0 {
                    return -1;
                }
            }
        }
    }

    fn dequeue(&mut self, samples: usize) {
        self.queue.copy_within(samples..self.queued, 0);
        self.queued -= samples;
    }

    fn create_resampler(&mut self, rate: i32) -> bool {
        let mono = self.api.mono();
        // SAFETY: valid layouts.
        self.resampler = unsafe {
            self.api.resampler(mono.0.as_ptr(), ffmpeg::SAMPLE_FORMAT_S16, rate, mono.0.as_ptr(), ffmpeg::SAMPLE_FORMAT_FLOAT, ffmpeg::OUTPUT_RATE)
        };
        !self.resampler.is_null()
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        let api = self.api;
        // SAFETY: each free takes null and nulls the pointer.
        unsafe {
            (api.swr_free)(&mut self.resampler);
            (api.av_frame_free)(&mut self.frame);
            (api.av_packet_free)(&mut self.packet);
            (api.avcodec_free_context)(&mut self.context);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::f32::consts::PI;

    pub(crate) fn sine(hz: f32, amplitude: f32, start: usize, n: usize) -> Vec<f32> {
        (start..start + n).map(|i| amplitude * (2.0 * PI * hz * i as f32 / 48_000.0).sin()).collect()
    }

    /// Fraction of the signal's energy at `hz` (Goertzel over whole cycles) and its RMS.
    pub(crate) fn tone(x: &[f32], hz: f32) -> (f32, f32) {
        let n = x.len();
        let (mut re, mut im) = (0.0f64, 0.0f64);
        for (i, &s) in x.iter().enumerate() {
            let w = 2.0 * std::f64::consts::PI * f64::from(hz) * i as f64 / 48_000.0;
            re += f64::from(s) * w.cos();
            im += f64::from(s) * w.sin();
        }
        let energy: f64 = x.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let at = 2.0 * (re * re + im * im) / n as f64;
        ((at / energy) as f32, (energy / n as f64).sqrt() as f32)
    }

    fn load() {
        ffmpeg::load(Some(&ffmpeg::test_dir())).unwrap();
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn msbc_round_trip_keeps_a_tone() {
        load();
        let mut encoder = FfmpegEncoder::new("sbc", &[("msbc", "1")], 16_000, 120).unwrap();
        let mut decoder = FfmpegDecoder::new("sbc", &[], 16_000, 16_000).unwrap();
        let input = sine(1000.0, 0.3, 0, 48_000);
        let mut output = Vec::new();
        let mut packet = [0u8; 64];
        let mut pcm = [0f32; 1536];
        for chunk in input.chunks(360) {
            assert!(encoder.push(chunk));
            loop {
                let n = encoder.next(&mut packet);
                assert!(n >= 0);
                if n == 0 {
                    break;
                }
                assert_eq!(n, 57);
                assert_eq!(packet[0], 0xAD);
                let samples = decoder.decode(&packet[..57], &mut pcm);
                assert!(samples >= 0);
                output.extend_from_slice(&pcm[..samples as usize]);
            }
        }
        assert!(output.len() > 40_000, "{}", output.len());
        let (share, rms) = tone(&output[4800..43_200], 1000.0);
        assert!(share > 0.95, "{share}");
        assert!((rms - 0.3 / 2f32.sqrt()).abs() < 0.03, "{rms}");
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn raw_pcm_round_trip_at_8_khz() {
        load();
        let mut encoder = FfmpegEncoder::pcm(8000).unwrap();
        let mut decoder = FfmpegDecoder::pcm(8000).unwrap();
        let input = sine(500.0, 0.5, 0, 48_000);
        let mut output = Vec::new();
        let mut bytes = [0u8; 512];
        let mut pcm = [0f32; 1536];
        for chunk in input.chunks(360) {
            assert!(encoder.push(chunk));
            let n = encoder.next(&mut bytes);
            assert!(n >= 0 && n % 2 == 0);
            let samples = decoder.decode(&bytes[..n as usize], &mut pcm);
            assert!(samples >= 0);
            output.extend_from_slice(&pcm[..samples as usize]);
        }
        let (share, rms) = tone(&output[4800..43_200], 500.0);
        assert!(share > 0.98, "{share}");
        assert!((rms - 0.5 / 2f32.sqrt()).abs() < 0.02, "{rms}");
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn aac_eld_stereo_mic_decoder_opens_and_survives_garbage() {
        load();
        let mut decoder = FfmpegDecoder::stereo_mic().unwrap();
        let mut pcm = [0f32; 1536];
        let samples = decoder.decode(&[0x5A; 100], &mut pcm);
        assert!(samples >= -1);
        assert_eq!(decoder.decode(&[0; 1025], &mut pcm), -1);
        decoder.flush();
        assert!(FfmpegDecoder::new("no-such-codec", &[], 0, 48_000).is_err());
    }
}
