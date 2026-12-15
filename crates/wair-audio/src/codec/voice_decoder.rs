//! HD voice uplink decoding (`VoiceDecoder.cs`).

use super::aac_decoder::FfmpegDecoder;
use super::ffmpeg;
use super::lc3::{Lc3Decoder, Lc3Encoder};

/// The voice link parameters the codecs need: the service's voice state (`wair_ipc::aap::VoiceLink`)
/// without its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceLink {
    /// HFP codec ID.
    pub codec: u16,
    /// Interval in slots of 0.625 ms.
    pub interval: u8,
    pub packet_in: u16,
    pub packet_out: u16,
}

pub const OUTPUT_RATE: i32 = ffmpeg::OUTPUT_RATE;
// HFP codec IDs. 127: one LC3 unit per 60-byte packet every 7.5 ms; 256: the same units spread over
// 160-byte packets every 20 ms, not aligned to them. 128 and 129 are believed to be AAC-ELD.
pub const CODEC_CVSD: u16 = 1;
pub const CODEC_MSBC: u16 = 2;
pub const CODEC_LC3: u16 = 127;
const CODEC_AAC_ELD: u16 = 128;
const CODEC_AAC_ELD_ALT: u16 = 129;
pub const CODEC_LC3_SPREAD: u16 = 256;

// Units of [u8 sequence][u8 length][frame]; LC3 frames are 7.5 ms, 58 bytes, 24 kHz codec rate
// (undocumented).
pub const UNIT_HEADER: usize = 2;
pub const LC3_FRAME_US: i32 = 7500;
pub const LC3_RATE: i32 = 24_000;
pub const LC3_FRAME_BYTES: usize = 58;
pub const LC3_FRAME_SAMPLES: usize = LC3_FRAME_US as usize * OUTPUT_RATE as usize / 1_000_000;
// mSBC packet: H2 header (0x01 + sequence byte), 57-byte frame (sync 0xAD), 1 pad byte; 120 samples
// at 16 kHz.
pub const MSBC_RATE: i32 = 16_000;
pub const MSBC_FRAME_BYTES: usize = 57;
pub const MSBC_PACKET_BYTES: usize = UNIT_HEADER + MSBC_FRAME_BYTES + 1;
const MSBC_SAMPLES: usize = 120 * OUTPUT_RATE as usize / MSBC_RATE as usize;
/// CVSD comes as linear s16le 8 kHz PCM (the service has the controller convert it), resampled in
/// chunks.
pub const CVSD_RATE: i32 = 8_000;
const CVSD_CHUNK_BYTES: usize = 320;
/// Longer gaps are a stall or dropped backlog, not radio loss: concealing them would only add delay.
const MAX_CONCEAL_UNITS: i32 = 8;
/// AAC-ELD: core rate.
const AAC_ELD_RATE: i32 = 24_000;
/// AAC-ELD: units each candidate config must decode before it is picked.
const PROBE_UNITS: usize = 4;
/// AAC-ELD: packets logged per link, and bytes of each.
const LOGGED_PACKETS: usize = 8;
const LOGGED_BYTES: usize = 64;
const MAX_UNIT_BYTES: usize = 512;
/// One 0x05 message (the AAP pipe's read buffer) plus a partial unit left from the previous one.
const BUFFER_BYTES: usize = 65536 + MAX_UNIT_BYTES;
/// Room [`VoiceDecoder::next`] needs in its output.
pub const MAX_UNIT_SAMPLES: usize = 1536;

/// mSBC frame of 16 kHz silence.
const MSBC_SILENCE: [u8; MSBC_FRAME_BYTES] = [
    0xAD, 0x00, 0x00, 0xC5, 0x00, 0x00, 0x00, 0x00, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D,
    0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6, 0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6D, 0xDD, 0xB6,
    0xDB, 0x77, 0x6D, 0xB6, 0xDD, 0xDB, 0x6D, 0xB7, 0x76, 0xDB, 0x6C,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Lc3,
    AacEld,
    Msbc,
    Cvsd,
}

/// HD voice uplink of one voice link to mono 48 kHz float: splits the service's 0x05 data into the
/// codec's units, decodes them, conceals lost ones and makes the downlink's silent unit. Mic thread
/// only.
pub struct VoiceDecoder {
    link: VoiceLink,
    kind: Kind,
    buffer: Box<[u8]>,
    start: usize,
    end: usize,
    /// The unit taken from the buffer (with its header, if any), decoded once the units lost before
    /// it are concealed.
    unit: Box<[u8]>,
    unit_length: usize,
    header: usize,
    held: bool,
    conceal: i32,
    next_sequence: i32,
    lc3: Option<Lc3Decoder>,
    ffmpeg: Option<FfmpegDecoder>,
    /// Samples of one decoded unit at 48 kHz: the length of a concealed one.
    frame_samples: usize,
    /// AAC-ELD: units carry the [sequence][length] header (decided from the first packet).
    framed: Option<bool>,
    /// AAC-ELD: units for the config probe, None once it ran.
    probe: Option<Vec<Vec<u8>>>,
    logged_packets: usize,
    silence: Option<Vec<u8>>,
    silence_changed: bool,
    silence_rms: f64,
    samples: i64,
    units: i64,
    lost: i64,
    concealed: i64,
    errors: i64,
    skipped_bytes: i64,
}

impl VoiceDecoder {
    /// None for a codec this app does not decode (logged); an error when the native decoder cannot
    /// load.
    pub fn create(link: VoiceLink) -> Result<Option<Self>, String> {
        let kind = match link.codec {
            CODEC_LC3 | CODEC_LC3_SPREAD => Kind::Lc3,
            CODEC_AAC_ELD | CODEC_AAC_ELD_ALT => Kind::AacEld,
            CODEC_MSBC => Kind::Msbc,
            CODEC_CVSD => Kind::Cvsd,
            _ => {
                log::warn!(target: "voice", "codec {} not handled, its uplink is ignored", link.codec);
                return Ok(None);
            }
        };
        Self::new(link, kind).map(Some)
    }

    fn new(link: VoiceLink, kind: Kind) -> Result<Self, String> {
        let mut d = Self {
            link,
            kind,
            buffer: vec![0; BUFFER_BYTES].into_boxed_slice(),
            start: 0,
            end: 0,
            unit: vec![0; MAX_UNIT_BYTES.max(usize::from(link.packet_in))].into_boxed_slice(),
            unit_length: 0,
            header: 0,
            held: false,
            conceal: 0,
            next_sequence: -1,
            lc3: None,
            ffmpeg: None,
            frame_samples: 0,
            framed: None,
            probe: Some(Vec::new()),
            logged_packets: 0,
            silence: None,
            silence_changed: false,
            silence_rms: f64::MAX,
            samples: 0,
            units: 0,
            lost: 0,
            concealed: 0,
            errors: 0,
            skipped_bytes: 0,
        };
        match kind {
            Kind::Lc3 => {
                d.lc3 = Some(Lc3Decoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE)?);
                d.frame_samples = LC3_FRAME_SAMPLES;
                d.silence = lc3_silence(d.frame_samples);
            }
            Kind::Msbc => {
                d.ffmpeg = Some(FfmpegDecoder::new("sbc", &[], MSBC_RATE, MSBC_RATE)?);
                d.frame_samples = MSBC_SAMPLES;
                d.silence = Some([&[0x01, 0x08][..], &MSBC_SILENCE, &[0x00]].concat());
            }
            Kind::Cvsd => {
                d.ffmpeg = Some(FfmpegDecoder::pcm(CVSD_RATE)?);
                d.silence = (link.packet_out > 0).then(|| vec![0; usize::from(link.packet_out)]);
            }
            // The config is picked from the first units; the silence is the quietest uplink unit.
            Kind::AacEld => {}
        }
        d.silence_changed = d.silence.is_some();
        log::info!(
            target: "voice",
            "codec {} ({kind:?}{}): interval {} slots, packets {} in / {} out",
            link.codec,
            if kind == Kind::AacEld { ", experimental" } else { "" },
            link.interval,
            link.packet_in,
            link.packet_out
        );
        Ok(d)
    }

    pub fn link(&self) -> VoiceLink {
        self.link
    }

    /// The downlink's silent unit when it changed since the last call (at start; AAC-ELD: a quieter
    /// uplink unit).
    pub fn take_silence(&mut self) -> Option<&[u8]> {
        if !self.silence_changed {
            return None;
        }
        self.silence_changed = false;
        self.silence.as_deref()
    }

    /// Appends one 0x05 message; [`Self::next`] then decodes it unit by unit.
    pub fn push(&mut self, data: &[u8]) {
        if self.kind == Kind::AacEld {
            self.log_packets(data);
            if self.framed.is_none() {
                let first = if self.link.packet_in > 0 { data.len().min(usize::from(self.link.packet_in)) } else { data.len() };
                let framed = units_cover(&data[..first]);
                self.framed = Some(framed);
                log::info!(
                    target: "voice",
                    "{}",
                    if framed { "AAC-ELD: packets carry [sequence][length] units, one access unit each" } else { "AAC-ELD: no unit headers, each packet is one access unit" }
                );
            }
        }
        self.buffer.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        // The buffer holds a whole message plus a partial unit; more than that is dropped.
        let n = data.len().min(self.buffer.len() - self.end);
        self.buffer[self.end..self.end + n].copy_from_slice(&data[..n]);
        self.end += n;
        self.skipped_bytes += (data.len() - n) as i64;
    }

    /// Decodes or conceals the next unit into `output` (room for [`MAX_UNIT_SAMPLES`]); 0 when no
    /// whole unit is left.
    pub fn next(&mut self, output: &mut [f32]) -> usize {
        loop {
            let samples = if self.conceal > 0 {
                self.conceal -= 1;
                self.concealed += 1;
                self.conceal_unit(output)
            } else if self.held {
                self.held = false;
                self.decode_unit(output)
            } else if self.take_unit() {
                continue;
            } else {
                return 0;
            };
            if samples > 0 {
                self.samples += samples as i64;
                return samples;
            }
        }
    }

    /// Moves the next whole unit from the buffer to `unit` (held) and counts the units lost before
    /// it (conceal).
    fn take_unit(&mut self) -> bool {
        match self.kind {
            Kind::Lc3 => self.take_framed(LC3_FRAME_BYTES),
            Kind::AacEld if self.framed == Some(true) => self.take_framed(0),
            Kind::AacEld => self.take_bytes(if self.link.packet_in > 0 { usize::from(self.link.packet_in) } else { self.end - self.start }),
            Kind::Msbc => self.take_msbc(),
            Kind::Cvsd => self.take_bytes((self.end - self.start).min(CVSD_CHUNK_BYTES) & !1),
        }
    }

    /// [sequence][length][payload] units; length 0 = any. A byte that cannot start a unit is skipped.
    fn take_framed(&mut self, length: usize) -> bool {
        while self.end - self.start >= UNIT_HEADER {
            let unit_length = usize::from(self.buffer[self.start + 1]);
            if unit_length == 0 || (length != 0 && unit_length != length) {
                self.start += 1;
                self.skipped_bytes += 1;
                continue;
            }
            if self.end - self.start < UNIT_HEADER + unit_length {
                return false;
            }
            self.count_lost(i32::from(self.buffer[self.start]), 256, 127);
            self.hold(self.start, UNIT_HEADER + unit_length, UNIT_HEADER + unit_length, UNIT_HEADER);
            return true;
        }
        false
    }

    fn take_bytes(&mut self, length: usize) -> bool {
        if length == 0 || self.end - self.start < length {
            return false;
        }
        self.hold(self.start, length, length, 0);
        true
    }

    /// Finds the next H2 header followed by an mSBC sync byte; the 2-bit H2 sequence shows up to 3
    /// lost packets.
    fn take_msbc(&mut self) -> bool {
        while self.end - self.start >= UNIT_HEADER + MSBC_FRAME_BYTES {
            let sequence = match self.buffer[self.start + 1] {
                0x08 => 0,
                0x38 => 1,
                0xC8 => 2,
                0xF8 => 3,
                _ => -1,
            };
            if self.buffer[self.start] != 0x01 || sequence < 0 || self.buffer[self.start + UNIT_HEADER] != 0xAD {
                self.start += 1;
                self.skipped_bytes += 1;
                continue;
            }
            self.count_lost(sequence, 4, 3);
            self.hold(self.start + UNIT_HEADER, MSBC_FRAME_BYTES, MSBC_PACKET_BYTES.min(self.end - self.start), 0);
            return true;
        }
        false
    }

    fn hold(&mut self, offset: usize, length: usize, consumed: usize, header: usize) {
        self.unit[..length].copy_from_slice(&self.buffer[offset..offset + length]);
        self.unit_length = length;
        self.header = header;
        self.held = true;
        self.start += consumed;
        self.units += 1;
    }

    /// Larger jumps than `max_lost` are a restart of the sequence, not loss.
    fn count_lost(&mut self, sequence: i32, modulo: i32, max_lost: i32) {
        if self.next_sequence >= 0 {
            let lost = (sequence - self.next_sequence + modulo) % modulo;
            if lost > 0 && lost <= max_lost {
                self.lost += i64::from(lost);
                self.conceal = lost.min(MAX_CONCEAL_UNITS);
            }
        }
        self.next_sequence = (sequence + 1) % modulo;
    }

    fn decode_unit(&mut self, output: &mut [f32]) -> usize {
        let (header, length) = (self.header, self.unit_length);
        let samples = match self.kind {
            Kind::Lc3 => {
                let lc3 = self.lc3.as_mut().expect("LC3 decoder");
                lc3.decode(&self.unit[header..length], output)
            }
            Kind::AacEld => self.decode_aac(output),
            _ => {
                let ffmpeg = self.ffmpeg.as_mut().expect("FFmpeg decoder");
                ffmpeg.decode(&self.unit[header..length], output)
            }
        };
        if samples >= 0 {
            return samples as usize;
        }
        self.errors += 1;
        self.conceal_unit(output)
    }

    /// LC3 conceals in the decoder; mSBC and AAC-ELD repeat silence; CVSD (PCM) has nothing to
    /// conceal.
    fn conceal_unit(&mut self, output: &mut [f32]) -> usize {
        if let Some(lc3) = self.lc3.as_mut() {
            let samples = lc3.decode(&[], output);
            if samples >= 0 {
                return samples as usize;
            }
        }
        output[..self.frame_samples].fill(0.0);
        self.frame_samples
    }

    /// The first units pick the config; then the quietest unit of the first second becomes the
    /// downlink silence.
    fn decode_aac(&mut self, output: &mut [f32]) -> i32 {
        let unit = &self.unit[self.header..self.unit_length];
        let Some(ffmpeg) = self.ffmpeg.as_mut() else {
            let Some(probe) = self.probe.as_mut() else {
                return 0;
            };
            probe.push(unit.to_vec());
            if probe.len() == PROBE_UNITS {
                let units = self.probe.take().unwrap_or_default();
                self.ffmpeg = pick_aac_config(&units, output);
            }
            return 0;
        };
        let samples = ffmpeg.decode(unit, output);
        if samples > 0 {
            self.frame_samples = samples as usize;
            if self.samples < i64::from(OUTPUT_RATE) {
                self.track_quietest(&output[..samples as usize]);
            }
        }
        samples
    }

    fn track_quietest(&mut self, samples: &[f32]) {
        let sum: f64 = samples.iter().map(|&s| f64::from(s * s)).sum();
        let rms = (sum / samples.len() as f64).sqrt();
        if rms < self.silence_rms {
            self.silence_rms = rms;
            self.silence = Some(self.unit[..self.unit_length].to_vec());
            self.silence_changed = true;
        }
    }

    /// The first packets of each AAC-ELD link, to show its framing.
    fn log_packets(&mut self, data: &[u8]) {
        let size = if self.link.packet_in > 0 { usize::from(self.link.packet_in) } else { data.len() };
        if size == 0 {
            return;
        }
        let mut offset = 0;
        while offset < data.len() && self.logged_packets < LOGGED_PACKETS {
            let packet = &data[offset..data.len().min(offset + size)];
            self.logged_packets += 1;
            log::info!(
                target: "voice",
                "AAC-ELD packet {}: {} bytes (message {}): {}",
                self.logged_packets,
                packet.len(),
                data.len(),
                hex(&packet[..packet.len().min(LOGGED_BYTES)])
            );
            offset += size;
        }
    }
}

impl Drop for VoiceDecoder {
    fn drop(&mut self) {
        log::info!(
            target: "voice",
            "codec {} ended: {} units, {} lost ({} concealed), {} decode errors, {} bytes skipped, {} ms decoded",
            self.link.codec,
            self.units,
            self.lost,
            self.concealed,
            self.errors,
            self.skipped_bytes,
            self.samples * 1000 / i64::from(OUTPUT_RATE)
        );
    }
}

/// The first candidate that decodes every probe unit without an error wins; the probe's audio is
/// dropped.
fn pick_aac_config(units: &[Vec<u8>], scratch: &mut [f32]) -> Option<FfmpegDecoder> {
    for (name, config, rate) in aac_eld_candidates() {
        let mut decoder = match FfmpegDecoder::new("aac", &config, AAC_ELD_RATE, rate) {
            Ok(d) => d,
            Err(e) => {
                log::info!(target: "voice", "AAC-ELD {name} ({}) not opened: {e}", hex(&config));
                continue;
            }
        };
        let mut total = 0;
        let mut failed = None;
        for (i, unit) in units.iter().enumerate() {
            let samples = decoder.decode(unit, scratch);
            if samples < 0 {
                failed = Some(i);
                break;
            }
            total += samples;
        }
        match failed {
            None if total > 0 => {
                log::info!(target: "voice", "AAC-ELD {name} ({}) decodes the first {} units ({total} samples)", hex(&config), units.len());
                return Some(decoder);
            }
            Some(i) => log::info!(target: "voice", "AAC-ELD {name} ({}) rejected: unit {} failed", hex(&config), i + 1),
            None => log::info!(target: "voice", "AAC-ELD {name} ({}) rejected: no samples", hex(&config)),
        }
    }
    log::warn!(target: "voice", "AAC-ELD: no config decodes the first {} units, uplink not decoded", units.len());
    None
}

/// Mono 24 kHz AAC-ELD with 480- and 512-sample frames, without and then with LD-SBR (dual rate,
/// 48 kHz out).
fn aac_eld_candidates() -> impl Iterator<Item = (String, Vec<u8>, i32)> {
    [false, true].into_iter().flat_map(|ld_sbr| {
        [true, false].into_iter().map(move |frame480| {
            (
                format!("{}-sample frames{}", if frame480 { 480 } else { 512 }, if ld_sbr { " + LD-SBR" } else { "" }),
                eld_config(frame480, ld_sbr),
                if ld_sbr { 2 * AAC_ELD_RATE } else { AAC_ELD_RATE },
            )
        })
    })
}

/// AudioSpecificConfig: AOT 39 (escaped), 24 kHz index, mono, ELDSpecificConfig, epConfig 0. The
/// LD-SBR header holds default values: the AirPods' real one is unknown.
fn eld_config(frame480: bool, ld_sbr: bool) -> Vec<u8> {
    let mut bits: u64 = 0;
    let mut count = 0;
    let mut put = |value: u64, width: u32| {
        bits = (bits << width) | value;
        count += width;
    };
    put(31, 5);
    put(39 - 32, 6);
    put(6, 4);
    put(1, 4);
    put(u64::from(frame480), 1);
    // Section, scalefactor and spectral data resilience off.
    put(0, 3);
    put(u64::from(ld_sbr), 1);
    if ld_sbr {
        // ldSbrSamplingRate dual rate, no CRC; sbr_header: amp res 1, start/stop freq 0, xover 0,
        // no extra headers.
        put(1, 1);
        put(0, 1);
        put(1, 1);
        put(0, 4);
        put(0, 4);
        put(0, 3);
        put(0, 2);
        put(0, 2);
    }
    // ELDEXT_TERM, then epConfig.
    put(0, 4);
    put(0, 2);
    let length = count.div_ceil(8);
    bits <<= length * 8 - count;
    (0..length).map(|i| (bits >> (8 * (length - 1 - i))) as u8).collect()
}

fn units_cover(packet: &[u8]) -> bool {
    let mut offset = 0;
    while packet.len().saturating_sub(offset) >= UNIT_HEADER && packet[offset + 1] != 0 {
        offset += UNIT_HEADER + usize::from(packet[offset + 1]);
    }
    offset == packet.len() && offset > 0
}

/// [0][58] + 7.5 ms of encoded silence; None when the encoder fails.
fn lc3_silence(frame_samples: usize) -> Option<Vec<u8>> {
    let Ok(mut encoder) = Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE) else {
        log::warn!(target: "voice", "LC3 encoder not created: no downlink silence");
        return None;
    };
    let zeros = vec![0f32; frame_samples];
    let mut unit = vec![0u8; UNIT_HEADER + LC3_FRAME_BYTES];
    unit[1] = LC3_FRAME_BYTES as u8;
    if !encoder.encode(&zeros, &mut unit[UNIT_HEADER..]) {
        log::warn!(target: "voice", "LC3 silence not encoded: no downlink silence");
        return None;
    }
    Some(unit)
}

/// Uppercase hex, as Convert.ToHexString.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::aac_decoder::tests::{sine, tone};
    use crate::codec::{ffmpeg as ff, lc3};

    #[test]
    fn eld_configs_are_the_expected_audio_specific_configs() {
        // 11111 000111 0110 0001 1 000 0 0000 00 -> F8 EC 30 00 (the 48 kHz stereo mic config has
        // index 3 where this has 6).
        assert_eq!(eld_config(true, false), [0xF8, 0xEC, 0x30, 0x00]);
        assert_eq!(eld_config(false, false), [0xF8, 0xEC, 0x20, 0x00]);
        assert_eq!(eld_config(true, true).len(), 6);
        let names: Vec<_> = aac_eld_candidates().map(|(n, _, r)| (n, r)).collect();
        assert_eq!(names[0], ("480-sample frames".to_string(), 24_000));
        assert_eq!(names[3], ("512-sample frames + LD-SBR".to_string(), 48_000));
    }

    #[test]
    fn units_cover_whole_packets_only() {
        assert!(units_cover(&[0, 2, 9, 9, 1, 1, 9]));
        assert!(!units_cover(&[0, 2, 9, 9, 1, 2, 9]));
        assert!(!units_cover(&[0, 0, 9]));
        assert!(!units_cover(&[]));
        assert!(!units_cover(&[5]));
    }

    #[test]
    fn constants_match_the_link_framing() {
        assert_eq!(LC3_FRAME_SAMPLES, 360);
        assert_eq!(MSBC_SAMPLES, 360);
        assert_eq!(MSBC_PACKET_BYTES, 60);
    }

    #[test]
    fn unknown_codecs_are_not_decoded() {
        let link = VoiceLink { codec: 3, interval: 12, packet_in: 60, packet_out: 60 };
        assert!(VoiceDecoder::create(link).unwrap().is_none());
    }

    /// An AAC-ELD decoder needs no DLL until its probe: framing and loss counting work without one.
    #[test]
    fn framed_units_count_lost_sequences() {
        let link = VoiceLink { codec: CODEC_AAC_ELD, interval: 12, packet_in: 0, packet_out: 0 };
        let mut d = VoiceDecoder::create(link).unwrap().unwrap();
        // Sequences 0, 1, then 4 (2 and 3 lost), with a stray byte before the last unit; the last
        // unit comes in two messages.
        d.push(&[0, 3, 1, 2, 3, 1, 3, 7, 7, 7, 0xEE, 4, 3, 5]);
        assert!(d.take_framed(3));
        assert_eq!(&d.unit[..d.unit_length], &[0, 3, 1, 2, 3]);
        assert!(d.take_framed(3));
        assert!(!d.take_framed(3));
        assert_eq!((d.skipped_bytes, d.lost), (1, 0));
        d.push(&[5, 5]);
        assert!(d.take_framed(3));
        assert_eq!(&d.unit[2..d.unit_length], &[5, 5, 5]);
        assert_eq!((d.lost, d.conceal), (2, 2));
        // Nothing decodes without a config: next() conceals nothing audible and returns 0.
        d.framed = Some(true);
        d.probe = None;
        let mut out = [0f32; MAX_UNIT_SAMPLES];
        assert_eq!(d.next(&mut out), 0);
        assert_eq!(d.concealed, 2);
    }

    #[test]
    fn msbc_packets_are_found_and_losses_counted() {
        let link = VoiceLink { codec: CODEC_AAC_ELD, interval: 12, packet_in: 0, packet_out: 0 };
        let mut d = VoiceDecoder::create(link).unwrap().unwrap();
        d.kind = Kind::Msbc;
        let packet = |h2: u8| [&[0x01, h2][..], &MSBC_SILENCE, &[0x00]].concat();
        let data = [&[0x55, 0x01][..], &packet(0x08), &packet(0x38), &packet(0xF8)].concat();
        d.push(&data);
        assert!(d.take_unit());
        assert_eq!(d.skipped_bytes, 2);
        assert_eq!(&d.unit[..d.unit_length], &MSBC_SILENCE);
        assert!(d.take_unit());
        assert_eq!(d.lost, 0);
        assert!(d.take_unit());
        // 0x38 (1) then 0xF8 (3): one lost.
        assert_eq!((d.lost, d.conceal), (1, 1));
        assert!(!d.take_unit());
    }

    fn lc3_link() -> VoiceLink {
        VoiceLink { codec: CODEC_LC3, interval: 12, packet_in: 60, packet_out: 60 }
    }

    #[test]
    #[ignore = "needs wpods_native.dll of the C# build"]
    fn lc3_uplink_decodes_and_conceals() {
        lc3::load(Some(&ff::test_dir())).unwrap();
        let mut d = VoiceDecoder::create(lc3_link()).unwrap().unwrap();
        let silence = d.take_silence().unwrap().to_vec();
        assert_eq!(silence.len(), 60);
        assert_eq!(&silence[..2], &[0, 58]);
        assert!(d.take_silence().is_none());
        let mut encoder = Lc3Encoder::new(LC3_FRAME_US, LC3_RATE, OUTPUT_RATE).unwrap();
        let input = sine(1000.0, 0.3, 0, 360 * 100);
        let mut message = Vec::new();
        for (i, chunk) in input.chunks(360).enumerate() {
            // Units 50 and 51 are lost on the air.
            if i == 50 || i == 51 {
                continue;
            }
            let mut unit = [0u8; 60];
            unit[0] = i as u8;
            unit[1] = 58;
            assert!(encoder.encode(chunk, &mut unit[2..]));
            message.extend_from_slice(&unit);
        }
        d.push(&message[..1000]);
        d.push(&message[1000..]);
        let mut out = vec![0f32; MAX_UNIT_SAMPLES];
        let mut decoded = Vec::new();
        loop {
            let n = d.next(&mut out);
            if n == 0 {
                break;
            }
            assert_eq!(n, 360);
            decoded.extend_from_slice(&out[..n]);
        }
        // Every unit, the lost ones concealed.
        assert_eq!(decoded.len(), 360 * 100);
        assert_eq!((d.lost, d.concealed), (2, 2));
        let (share, _) = tone(&decoded[3600..360 * 50], 1000.0);
        assert!(share > 0.97, "{share}");
        // Concealment keeps the tone going, roughly.
        let (share, _) = tone(&decoded[3600..], 1000.0);
        assert!(share > 0.9, "{share}");
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn msbc_uplink_decodes_with_silence_unit() {
        ff::load(Some(&ff::test_dir())).unwrap();
        let link = VoiceLink { codec: CODEC_MSBC, interval: 12, packet_in: 60, packet_out: 60 };
        let mut d = VoiceDecoder::create(link).unwrap().unwrap();
        let silence = d.take_silence().unwrap().to_vec();
        assert_eq!(silence.len(), MSBC_PACKET_BYTES);
        let mut out = vec![0f32; MAX_UNIT_SAMPLES];
        // Sequence 0 then 1 (0x38); the same H2 byte twice would read as 3 lost packets.
        let mut second = silence.clone();
        second[1] = 0x38;
        d.push(&[silence, second].concat());
        // The resampler holds back a few samples at first.
        for _ in 0..2 {
            let n = d.next(&mut out);
            assert!(n > 300 && n <= 360, "{n}");
            assert!(out[..n].iter().all(|s| s.abs() < 0.01));
        }
        assert_eq!(d.next(&mut out), 0);
    }

    #[test]
    #[ignore = "needs the FFmpeg DLLs of the C# build"]
    fn aac_eld_candidates_open() {
        ff::load(Some(&ff::test_dir())).unwrap();
        // The plain ELD configs open; FFmpeg may refuse the LD-SBR ones (then they are skipped).
        for (name, config, rate) in aac_eld_candidates().take(2) {
            assert!(FfmpegDecoder::new("aac", &config, AAC_ELD_RATE, rate).is_ok(), "{name}");
        }
        // A probe of garbage picks no config, without crashing.
        let mut scratch = vec![0f32; MAX_UNIT_SAMPLES];
        assert!(pick_aac_config(&vec![vec![0x5A; 40]; PROBE_UNITS], &mut scratch).is_none());
    }
}
