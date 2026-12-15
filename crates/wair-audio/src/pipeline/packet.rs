//! The AirPods' AAP audio packets as the mic pipeline reads them: the 0x58 stereo mic stream's
//! records, the 0x0E audio state report, the AU timeline and the level meter (`MicPipeline.cs`).

/// 0x58 packet header: 04 00 04 00 58 00 01 00, then the stream's own header.
pub const HEADER_LENGTH: usize = 22;
/// One record's header: u32 LE timestamp + u8 AU length.
pub const RECORD_HEADER_LENGTH: usize = 5;
/// AU timestamps count 24 kHz ticks, 180 per 7.5 ms AU.
pub const AU_TICKS: u32 = 180;

/// AACP START of the stereo mic stream.
pub const START_MICROPHONE: [u8; 19] =
    [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x01, 0x82, 0x00, 0x00, 0x00, 0x04, 0x96, 0x00];
/// AACP_STOP_AUDIO.
pub const STOP_MICROPHONE: [u8; 12] = [0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x03, 0x01];

/// Audio state report: 04 00 04 00 0E 00, source address (6 bytes, zero when none), state bits.
/// Returns the state bits.
pub fn audio_state(packet: &[u8]) -> Option<u8> {
    (packet.len() == 13 && packet[0] == 0x04 && packet[2] == 0x04 && packet[4] == 0x0E).then(|| packet[12])
}

/// Audio state bit: call audio (counts only while Hands-Free is on: AirPods Pro 3 set it with a
/// bud taken out).
pub const STATE_CALL_AUDIO: u8 = 0x01;
/// Audio state bit: the mic streams.
pub const STATE_MIC_ON: u8 = 0x20;

/// A 0x58 stereo mic audio packet.
pub fn is_stereo_mic(packet: &[u8]) -> bool {
    packet.len() >= HEADER_LENGTH
        && packet[0] == 0x04
        && packet[2] == 0x04
        && packet[4] == 0x58
        && packet[6] == 0x01
        && packet[7] == 0x00
}

/// The records of a 0x58 packet: (timestamp, AU). A malformed record (length 0 or past the end)
/// ends the packet.
pub fn records(packet: &[u8]) -> Records<'_> {
    Records { packet, offset: HEADER_LENGTH }
}

pub struct Records<'a> {
    packet: &'a [u8],
    offset: usize,
}

impl<'a> Iterator for Records<'a> {
    type Item = (u32, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let p = self.packet;
        if p.len() < self.offset + RECORD_HEADER_LENGTH {
            return None;
        }
        let o = self.offset;
        let length = usize::from(p[o + 4]);
        let start = o + RECORD_HEADER_LENGTH;
        if length == 0 || start + length > p.len() {
            self.offset = p.len();
            return None;
        }
        self.offset = start + length;
        Some((u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]), &p[start..start + length]))
    }
}

/// Position on the AirPods' clock (48 kHz samples) of the next sample written, -1 until the first
/// AU; and the AU timestamp expected next (24 kHz units). Lost AUs move the position on, so the
/// jitter buffer conceals them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeline {
    pub position: i64,
    pub next_timestamp: u32,
}

impl Default for Timeline {
    fn default() -> Self { Self { position: -1, next_timestamp: 0 } }
}

impl Timeline {
    /// An AU later than expected means the ones between were lost: the position skips them.
    pub fn track(&mut self, timestamp: u32) {
        if self.position < 0 {
            self.position = i64::from(timestamp) * 2;
        } else {
            let lost = timestamp.wrapping_sub(self.next_timestamp) as i32;
            if lost > 0 {
                self.position += i64::from(lost) * 2;
            }
        }
        self.next_timestamp = timestamp.wrapping_add(AU_TICKS);
    }

    /// The AU just tracked failed to decode: counted as lost, so the position moves past it.
    pub fn reject(&mut self) { self.next_timestamp = self.next_timestamp.wrapping_sub(AU_TICKS); }
}

/// RMS and peak of the samples added since the last [`LevelMeter::take`], in dBFS (full scale = 1).
#[derive(Clone, Copy, Debug, Default)]
pub struct LevelMeter {
    sum: f64,
    peak: f32,
    count: u64,
}

impl LevelMeter {
    pub fn add(&mut self, sample: f32) {
        self.sum += f64::from(sample * sample);
        self.peak = self.peak.max(sample.abs());
        self.count += 1;
    }

    pub fn take(&mut self) -> String {
        let text = if self.count == 0 {
            "no samples".to_string()
        } else {
            format!("rms {:.1} dBFS, peak {:.1} dBFS", dbfs((self.sum / self.count as f64).sqrt()), dbfs(f64::from(self.peak)))
        };
        *self = Self::default();
        text
    }
}

/// Silence floors at -120 dBFS instead of -infinity.
fn dbfs(value: f64) -> f64 { 20.0 * value.max(1e-6).log10() }

/// A 0x58 packet with these (timestamp, AU) records.
#[cfg(test)]
pub(crate) fn stereo_mic_packet(records: &[(u32, &[u8])]) -> Vec<u8> {
    let mut p = vec![0x04, 0x00, 0x04, 0x00, 0x58, 0x00, 0x01, 0x00];
    p.resize(HEADER_LENGTH, 0);
    for (timestamp, au) in records {
        p.extend_from_slice(&timestamp.to_le_bytes());
        p.push(au.len() as u8);
        p.extend_from_slice(au);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_follow_the_22_byte_header() {
        let p = stereo_mic_packet(&[(1000, &[1, 2, 3]), (1180, &[4; 200])]);
        assert!(is_stereo_mic(&p));
        let r: Vec<_> = records(&p).collect();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0], (1000, &[1u8, 2, 3][..]));
        assert_eq!(r[1].0, 1180);
        assert_eq!(r[1].1.len(), 200);
    }

    #[test]
    fn a_malformed_record_ends_the_packet() {
        let mut p = stereo_mic_packet(&[(0, &[9; 4])]);
        // Zero length.
        p.extend_from_slice(&[0, 0, 0, 0, 0]);
        p.extend_from_slice(&[0, 0, 0, 0, 2, 7, 7]);
        assert_eq!(records(&p).count(), 1);
        // Longer than what is left.
        let mut q = stereo_mic_packet(&[(0, &[9; 4])]);
        q.extend_from_slice(&[0, 0, 0, 0, 10, 1, 2]);
        assert_eq!(records(&q).count(), 1);
        // A trailing partial record header.
        let mut s = stereo_mic_packet(&[(0, &[9; 4])]);
        s.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(records(&s).count(), 1);
    }

    #[test]
    fn only_0x58_data_packets_are_audio() {
        let p = stereo_mic_packet(&[]);
        assert!(is_stereo_mic(&p));
        assert!(!is_stereo_mic(&p[..HEADER_LENGTH - 1]));
        let mut q = p.clone();
        q[6] = 0x02;
        assert!(!is_stereo_mic(&q));
        let mut r = p.clone();
        r[4] = 0x59;
        assert!(!is_stereo_mic(&r));
    }

    #[test]
    fn the_audio_state_report_is_13_bytes() {
        let mut p = [0x04, 0x00, 0x04, 0x00, 0x0E, 0x00, 0, 0, 0, 0, 0, 0, 0x21];
        assert_eq!(audio_state(&p), Some(0x21));
        p[4] = 0x0F;
        assert_eq!(audio_state(&p), None);
        assert_eq!(audio_state(&[0x04, 0x00, 0x04, 0x00, 0x0E, 0x00]), None);
    }

    #[test]
    fn the_timeline_starts_at_the_first_au_and_skips_lost_ones() {
        let mut t = Timeline::default();
        t.track(1000);
        assert_eq!(t.position, 2000);
        assert_eq!(t.next_timestamp, 1180);
        // The sample count moves the position in the pipeline; here only the timestamps.
        t.position += 360;
        t.track(1180);
        assert_eq!(t.position, 2360);
        // Two AUs lost: 360 ticks = 720 samples skipped.
        t.track(1540 + 180);
        assert_eq!(t.position, 2360 + 720);
        // An AU earlier than expected (reordered) does not move it back.
        t.track(1000);
        assert_eq!(t.position, 2360 + 720);
        assert_eq!(t.next_timestamp, 1180);
    }

    #[test]
    fn the_timeline_wraps_with_the_u32_timestamp() {
        let mut t = Timeline::default();
        t.track(u32::MAX - 100);
        let start = t.position;
        t.track((u32::MAX - 100).wrapping_add(AU_TICKS * 2));
        assert_eq!(t.position, start + i64::from(AU_TICKS) * 2);
    }

    #[test]
    fn a_rejected_au_counts_as_lost() {
        let mut t = Timeline::default();
        t.track(0);
        t.reject();
        t.track(180);
        // The rejected AU's 180 ticks are skipped.
        assert_eq!(t.position, 360);
    }

    #[test]
    fn the_meter_reports_dbfs_and_resets() {
        let mut m = LevelMeter::default();
        assert_eq!(m.take(), "no samples");
        for _ in 0..100 {
            m.add(0.5);
            m.add(-0.5);
        }
        assert_eq!(m.take(), "rms -6.0 dBFS, peak -6.0 dBFS");
        m.add(0.0);
        assert_eq!(m.take(), "rms -120.0 dBFS, peak -120.0 dBFS");
    }
}
