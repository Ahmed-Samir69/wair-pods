//! HD voice and Windows' A2DP stream (`HciProxy.Avdtp.cs`). AirPods do not take Windows' A2DP
//! stream and our voice link at once (a voice link setup times out while it streams). While our
//! voice link is up, Windows' A2DP stream to the pair is held: suspended at the AirPods with our
//! own AVDTP SUSPEND, Windows' media packets dropped (their buffers reported completed), and
//! Windows' own START and SUSPEND answered here; afterwards the stream is started again if Windows
//! still plays.

// The engine (ported later) calls this API.
#![allow(dead_code)]

use std::collections::HashMap;

use super::proxy::{Core, HciProxy, Link, State, Timer, for_each_packet, u16_at};

pub(crate) const AVDTP_PSM: u16 = 0x0019;
pub(crate) const AVDTP_OPEN: u8 = 0x06;
pub(crate) const AVDTP_START: u8 = 0x07;
pub(crate) const AVDTP_CLOSE: u8 = 0x08;
pub(crate) const AVDTP_SUSPEND: u8 = 0x09;
pub(crate) const AVDTP_SET_CONFIGURATION: u8 = 0x03;
const AVDTP_ANSWER_TIMEOUT_MS: u64 = 1000;

/// Windows' view and the AirPods' real state of the A2DP stream on one link.
#[derive(Debug)]
pub(crate) struct AvdtpState {
    /// Tells this stream session from a later one on the same link.
    pub(crate) id: u64,
    pub(crate) signal_local: u16,
    pub(crate) signal_remote: u16,
    pub(crate) media_remote: u16,
    /// ACP SEID of the stream (the AirPods' sink endpoint).
    pub(crate) seid: u8,
    /// The AirPods stream (Windows' START went through, or ours was accepted).
    pub(crate) streaming: bool,
    /// Windows believes it streams (its START answered, by the AirPods or here).
    pub(crate) windows_streaming: bool,
    pub(crate) last_windows_label: i32,
    /// Transaction label of our command waiting for its answer, -1 when none.
    pub(crate) own_label: i32,
    /// Our commands sent so far, so a timeout only acts for the command it was started for.
    pub(crate) own_sent: u32,
}

impl AvdtpState {
    fn new(id: u64, signal_local: u16, signal_remote: u16) -> Self {
        Self {
            id,
            signal_local,
            signal_remote,
            media_remote: 0,
            seid: 0,
            streaming: false,
            windows_streaming: false,
            last_windows_label: 0,
            own_label: -1,
            own_sent: 0,
        }
    }
}

fn name(signal: u8) -> &'static str {
    if signal == AVDTP_SUSPEND { "SUSPEND" } else { "START" }
}

impl HciProxy {
    /// Windows' ACL OUT transfer: notes its AVDTP channels and stream state; true when it must not
    /// reach the radio (held media, or a START/SUSPEND answered here), in which case Windows gets it
    /// completed as sent.
    pub fn filter_windows_acl(&self, packets: &[u8]) -> bool {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        let mut drop = true;
        let mut any = false;
        for_each_packet(packets, |handle, pb, payload| {
            any = true;
            let dropped = links.get_mut(&handle).is_some_and(|link| core.on_windows_packet(link, pb, payload));
            if !dropped {
                drop = false;
            }
        });
        if !any || !drop {
            return false;
        }
        for_each_packet(packets, |handle, _, _| complete_dropped(links, core, handle));
        true
    }
}

/// Windows counts every ACL packet it sends until the controller reports it completed: a dropped
/// one is reported here.
fn complete_dropped(links: &HashMap<u16, Link>, core: &mut Core, handle: u16) {
    let Some(link) = links.get(&handle) else { return };
    if !core.counted(link) {
        return;
    }
    let [h0, h1] = handle.to_le_bytes();
    core.events_out.add(vec![0x13, 5, 1, h0, h1, 1, 0]);
    core.events_out.end();
}

/// An inbound AVDTP response to our own SUSPEND or START: never reaches Windows.
pub(crate) fn is_own_avdtp_answer(link: &Link, cid: u16, l2data: &[u8]) -> bool {
    link.avdtp.as_ref().is_some_and(|a| {
        a.own_label >= 0 && cid == a.signal_local && l2data.len() >= 2 && i32::from(l2data[0] >> 4) == a.own_label && matches!(l2data[0] & 0x03, 0x02 | 0x03)
    })
}

impl Core {
    /// True when the packet is dropped.
    fn on_windows_packet(&mut self, link: &mut Link, pb: u8, payload: &[u8]) -> bool {
        if pb == 1 {
            return link.dropping_pdu;
        }
        link.dropping_pdu = false;
        if payload.len() < 4 {
            return false;
        }
        let cid = u16_at(payload, 2);
        let data = &payload[4..];
        if cid == 0x0001 {
            self.note_windows_signaling(link, data);
            self.note_windows_rfcomm(link, data);
            return false;
        }
        let held = link.a2dp_held;
        let Some(a) = link.avdtp.as_mut() else { return false };
        if cid == a.media_remote && held {
            link.dropping_pdu = usize::from(u16_at(payload, 0)) + 4 > payload.len();
            return true;
        }
        if cid != a.signal_remote || data.len() < 2 || (data[0] & 0x0F) != 0 {
            // Not a single-packet AVDTP command.
            return false;
        }
        let label = data[0] >> 4;
        let signal = data[1] & 0x3F;
        a.last_windows_label = i32::from(label);
        if matches!(signal, AVDTP_SET_CONFIGURATION | AVDTP_OPEN | AVDTP_START | AVDTP_SUSPEND) && data.len() >= 3 {
            a.seid = data[2] >> 2;
        }
        match signal {
            AVDTP_START => {
                a.windows_streaming = true;
                if held {
                    self.answer_windows(link, label, signal);
                    return true;
                }
                a.streaming = true;
            }
            AVDTP_SUSPEND => {
                a.windows_streaming = false;
                if held {
                    self.answer_windows(link, label, signal);
                    return true;
                }
                a.streaming = false;
            }
            AVDTP_CLOSE => {
                a.windows_streaming = false;
                a.streaming = false;
            }
            _ => {}
        }
        false
    }

    /// L2CAP Connection Request / Response from Windows: which channels carry AVDTP (signaling
    /// first, then media).
    fn note_windows_signaling(&mut self, link: &mut Link, sig: &[u8]) {
        let mut at = 0;
        while at + 4 <= sig.len() {
            let code = sig[at];
            let id = sig[at + 1];
            let length = usize::from(u16_at(sig, at + 2));
            let d = &sig[at + 4..at + 4 + length.min(sig.len() - at - 4)];
            if code == 0x02 && d.len() >= 4 && u16_at(d, 0) == AVDTP_PSM {
                link.avdtp_requests.insert(id, u16_at(d, 2));
            } else if code == 0x03 && d.len() >= 8 && u16_at(d, 4) == 0 && link.avdtp_incoming.remove(&u16_at(d, 2)) {
                // Windows accepted the AirPods' AVDTP channel: DCID is Windows' end, SCID theirs.
                self.add_avdtp_channel(link, u16_at(d, 0), u16_at(d, 2));
            }
            at += 4 + length;
        }
    }

    /// Inbound L2CAP signaling for Windows (start of the PDU): the AirPods' side of AVDTP channels.
    pub(crate) fn note_inbound_signaling(&mut self, link: &mut Link, sig: &[u8]) {
        if sig.len() < 8 {
            return;
        }
        let code = sig[0];
        let id = sig[1];
        let d = &sig[4..];
        if code == 0x03
            && let Some(local) = link.avdtp_requests.remove(&id)
        {
            // Connection Response to Windows' request: DCID is the AirPods' end (result checked by use).
            self.add_avdtp_channel(link, local, u16_at(d, 0));
        } else if code == 0x02 && u16_at(d, 0) == AVDTP_PSM {
            link.avdtp_incoming.insert(u16_at(d, 2));
        } else {
            self.note_inbound_rfcomm(link, code, id, d);
        }
    }

    fn add_avdtp_channel(&mut self, link: &mut Link, local: u16, remote: u16) {
        match link.avdtp.as_mut() {
            Some(a) if a.media_remote == 0 => {
                a.media_remote = remote;
                log::info!(target: "a2dp", "{:012X}: AVDTP media 0x{local:04X}/0x{remote:04X}", link.address);
            }
            _ => {
                // A new signaling channel starts a new stream session.
                link.avdtp = Some(AvdtpState::new(self.serial(), local, remote));
                log::info!(target: "a2dp", "{:012X}: AVDTP signaling 0x{local:04X}/0x{remote:04X}", link.address);
            }
        }
    }

    pub(crate) fn on_own_avdtp_answer(&mut self, link: &mut Link, l2data: &[u8]) {
        if l2data.len() < 2 {
            return;
        }
        let Some(a) = link.avdtp.as_mut() else { return };
        a.own_label = -1;
        let accepted = (l2data[0] & 0x03) == 0x02;
        let signal = l2data[1] & 0x3F;
        if accepted {
            log::info!(target: "a2dp", "{:012X}: our AVDTP {} accepted", link.address, name(signal));
        } else {
            log::info!(target: "a2dp", "{:012X}: our AVDTP {} rejected, error 0x{:02X}", link.address, name(signal), l2data.get(2).copied().unwrap_or(0));
        }
        if signal == AVDTP_SUSPEND {
            a.streaming = !accepted;
            self.continue_voice_after_suspend(link);
            if accepted && !link.a2dp_held && link.avdtp.as_ref().is_some_and(|a| a.windows_streaming) {
                // The voice link ended while our SUSPEND was on its way: Windows still plays.
                self.send_own_avdtp(link, AVDTP_START);
            }
        } else if accepted {
            a.streaming = true;
        }
    }

    /// Holds the pair's A2DP stream for a voice link: true when a SUSPEND went out and the voice
    /// link waits for its answer (`continue_voice_after_suspend`), false when it may start at once.
    pub(crate) fn hold_a2dp(&mut self, link: &mut Link) -> bool {
        link.a2dp_held = true;
        if !link.avdtp.as_ref().is_some_and(|a| a.streaming && a.seid > 0) {
            return false;
        }
        self.send_own_avdtp(link, AVDTP_SUSPEND);
        true
    }

    /// Lets the stream play again after a voice link: started again at the AirPods if Windows still plays.
    pub(crate) fn release_a2dp(&mut self, link: &mut Link) {
        if !link.a2dp_held {
            return;
        }
        link.a2dp_held = false;
        link.dropping_pdu = false;
        if link.avdtp.as_ref().is_some_and(|a| a.windows_streaming && !a.streaming && a.seid > 0) {
            self.send_own_avdtp(link, AVDTP_START);
        }
    }

    fn send_own_avdtp(&mut self, link: &mut Link, signal: u8) {
        let Some(a) = link.avdtp.as_mut() else { return };
        // A label Windows is unlikely to use next, so its answer is told apart from Windows' own.
        a.own_label = (a.last_windows_label + 8) & 0x0F;
        a.own_sent += 1;
        let sent = a.own_sent;
        log::info!(target: "a2dp", "{:012X}: our AVDTP {} for SEID {}", link.address, name(signal), a.seid);
        let command = [(a.own_label << 4) as u8, signal, a.seid << 2];
        let (remote, avdtp_id) = (a.signal_remote, a.id);
        self.send_l2cap(link.handle, remote, &command);
        self.schedule(AVDTP_ANSWER_TIMEOUT_MS, Timer::OwnAvdtpTimeout { handle: link.handle, link_id: link.id, avdtp_id, signal, sent });
    }

    /// Answers Windows' START or SUSPEND as accepted while the stream is held.
    fn answer_windows(&mut self, link: &Link, label: u8, signal: u8) {
        log::info!(
            target: "a2dp",
            "{:012X}: Windows' AVDTP {} answered here (stream held for the voice link)",
            link.address,
            if signal == AVDTP_START { "START" } else { "SUSPEND" }
        );
        let Some(a) = link.avdtp.as_ref() else { return };
        let mut frame = Vec::with_capacity(10);
        frame.extend_from_slice(&(link.handle | (0b10 << 12)).to_le_bytes());
        frame.extend_from_slice(&(4u16 + 2).to_le_bytes());
        frame.extend_from_slice(&2u16.to_le_bytes());
        frame.extend_from_slice(&a.signal_local.to_le_bytes());
        frame.push((label << 4) | 0x02);
        frame.push(signal);
        self.acl_out.add(frame);
        self.acl_out.end();
    }
}

impl State {
    /// No answer in time: the label is freed (else Windows' answer with it would be taken for ours).
    /// A SUSPEND counts as done, so the stream is started again afterwards (a START to a stream that
    /// still plays is only refused).
    pub(crate) fn own_avdtp_timeout(&mut self, handle: u16, link_id: u64, avdtp_id: u64, signal: u8, sent: u32) {
        let State { links, core } = self;
        let Some(link) = links.get_mut(&handle).filter(|l| l.id == link_id) else { return };
        let Some(a) = link.avdtp.as_mut().filter(|a| a.id == avdtp_id) else { return };
        if a.own_label < 0 || a.own_sent != sent {
            return;
        }
        log::warn!(target: "a2dp", "{:012X}: no answer to our AVDTP {}", link.address, name(signal));
        a.own_label = -1;
        if signal == AVDTP_SUSPEND {
            a.streaming = false;
            core.continue_voice_after_suspend(link);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::proxy::testing::*;
    use super::super::voice::testing::*;
    use crate::rfcomm;
    use wair_ipc::aap as msg;

    fn from_windows(rig: &Rig, pb: u16, l2cap: &[u8]) -> bool {
        rig.proxy.filter_windows_acl(&acl(HANDLE, pb, l2cap))
    }

    fn windows_avdtp(rig: &Rig, cid: u16, data: &[u8]) -> bool {
        from_windows(rig, 0b00, &l2(cid, data))
    }

    /// Windows opens A2DP: signaling 0x0060 (AirPods' end 0x0045), media 0x0061 (0x0046).
    fn windows_opens_a2dp(rig: &Rig) {
        assert!(!from_windows(rig, 0b00, &l2(0x0001, &sig(0x02, 0x05, &[0x19, 0x00, 0x60, 0x00]))));
        rig.signal_in(0x03, 0x05, &[0x45, 0x00, 0x60, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert!(!from_windows(rig, 0b00, &l2(0x0001, &sig(0x02, 0x06, &[0x19, 0x00, 0x61, 0x00]))));
        rig.signal_in(0x03, 0x06, &[0x46, 0x00, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(rig.windows_acl().len(), 2);
    }

    /// Windows' START for SEID 1 with transaction label 3: passed on.
    fn windows_starts(rig: &Rig) {
        assert!(!windows_avdtp(rig, 0x0045, &[0x30, 0x07, 0x04]));
    }

    fn completed() -> Vec<u8> {
        let [h0, h1] = HANDLE.to_le_bytes();
        vec![0x13, 0x05, 0x01, h0, h1, 0x01, 0x00]
    }

    fn bcs_127() -> Vec<(u16, u16, Vec<u8>)> {
        vec![(HANDLE, HF_REMOTE, rfcomm::data(6, b"\r\n+BCS: 127\r\n"))]
    }

    #[test]
    fn voice_link_holds_windows_a2dp_stream() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        // Our SUSPEND for SEID 1 with label (3 + 8) & 0xF; the codec waits for its answer.
        assert_eq!(rig.sent(), [(HANDLE, 0x0045, vec![0xB0, 0x09, 0x04])]);
        // Windows' media is dropped and reported completed, continuation fragments too.
        rig.windows_events();
        assert!(windows_avdtp(&rig, 0x0046, &[0x80, 0x60, 0x00, 0x01]));
        assert_eq!(rig.windows_events(), [completed()]);
        let media = l2(0x0046, &[0x80; 30]);
        assert!(from_windows(&rig, 0b00, &media[..10]));
        assert!(from_windows(&rig, 0b01, &media[10..]));
        assert_eq!(rig.windows_events(), [completed(), completed()]);
        // The AirPods accept: Windows never sees it; the codec selection goes on.
        rig.l2cap_in(0x0060, &[0xB2, 0x09]);
        assert!(rig.windows_acl().is_empty());
        assert_eq!(rig.sent(), bcs_127());
        // Windows' START while held: accepted here, never sent.
        assert!(windows_avdtp(&rig, 0x0045, &[0x40, 0x07, 0x04]));
        assert_eq!(rig.windows_acl(), [acl(HANDLE, 0b10, &l2(0x0060, &[0x42, 0x07]))]);
        assert_eq!(rig.windows_events(), [completed()]);
        assert!(rig.sent().is_empty());
        // Windows' other signaling passes.
        assert!(!windows_avdtp(&rig, 0x0045, &[0x50, 0x0C, 0x04]));
        // The voice link stopped: the stream started again, label (5 + 8) & 0xF.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert_eq!(rig.sent(), [(HANDLE, 0x0045, vec![0xD0, 0x07, 0x04])]);
        rig.l2cap_in(0x0060, &[0xD2, 0x07]);
        assert!(rig.windows_acl().is_empty());
        // Media flows again.
        assert!(!windows_avdtp(&rig, 0x0046, &[0x80]));
        assert!(rig.windows_events().is_empty());
    }

    #[test]
    fn no_answer_to_our_suspend_goes_on_after_a_second() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        rig.sent();
        rig.advance(999);
        assert!(rig.sent().is_empty());
        rig.advance(1);
        assert_eq!(rig.sent(), bcs_127());
        // A late answer with the freed label is Windows' business.
        let late = l2(0x0060, &[0xB2, 0x09]);
        rig.l2cap_in(0x0060, &[0xB2, 0x09]);
        assert_eq!(rig.windows_acl(), [acl(HANDLE, 0b10, &late)]);
    }

    #[test]
    fn rejected_suspend_still_lets_the_voice_link_go_on() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        rig.sent();
        // Reject, error 0x31: consumed, the stream counts as playing.
        rig.l2cap_in(0x0060, &[0xB3, 0x09, 0x31]);
        assert!(rig.windows_acl().is_empty());
        assert_eq!(rig.sent(), bcs_127());
        // Stopped: no START for a stream that still plays.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert!(rig.sent().is_empty());
    }

    #[test]
    fn a_stream_not_playing_is_not_suspended() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        // Windows suspends it itself.
        assert!(!windows_avdtp(&rig, 0x0045, &[0x40, 0x09, 0x04]));
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        assert_eq!(rig.sent(), bcs_127());
        // Windows' SUSPEND while held: answered here.
        assert!(windows_avdtp(&rig, 0x0045, &[0x50, 0x09, 0x04]));
        assert_eq!(rig.windows_acl(), [acl(HANDLE, 0b10, &l2(0x0060, &[0x52, 0x09]))]);
        // Stopped: Windows does not play, nothing to start.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert!(rig.sent().is_empty());
    }

    #[test]
    fn suspend_answered_after_the_voice_link_ended_starts_the_stream_again() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        rig.sent();
        // Stopped while our SUSPEND is on its way: the stream still counts as playing.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert!(rig.sent().is_empty());
        rig.l2cap_in(0x0060, &[0xB2, 0x09]);
        assert_eq!(rig.sent(), [(HANDLE, 0x0045, vec![0xB0, 0x07, 0x04])]);
    }

    #[test]
    fn channels_opened_by_the_airpods_are_noted() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        // The AirPods open signaling and media; Windows accepts (DCID its end, SCID theirs).
        rig.signal_in(0x02, 0x11, &[0x19, 0x00, 0x47, 0x00]);
        assert!(!from_windows(&rig, 0b00, &l2(0x0001, &sig(0x03, 0x11, &[0x62, 0x00, 0x47, 0x00, 0x00, 0x00, 0x00, 0x00]))));
        rig.signal_in(0x02, 0x12, &[0x19, 0x00, 0x48, 0x00]);
        assert!(!from_windows(&rig, 0b00, &l2(0x0001, &sig(0x03, 0x12, &[0x63, 0x00, 0x48, 0x00, 0x00, 0x00, 0x00, 0x00]))));
        assert_eq!(rig.windows_acl().len(), 2);
        // Windows' SET CONFIGURATION names SEID 2, then it starts with label 1.
        assert!(!windows_avdtp(&rig, 0x0047, &[0x00, 0x03, 0x08, 0x04]));
        assert!(!windows_avdtp(&rig, 0x0047, &[0x10, 0x07, 0x08]));
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        assert_eq!(rig.sent(), [(HANDLE, 0x0047, vec![0x90, 0x09, 0x08])]);
        rig.windows_events();
        assert!(windows_avdtp(&rig, 0x0048, &[0x80]));
        assert_eq!(rig.windows_events(), [completed()]);
    }

    #[test]
    fn without_voice_nothing_is_held() {
        let rig = Rig::new();
        rig.connect();
        windows_opens_a2dp(&rig);
        windows_starts(&rig);
        assert!(!windows_avdtp(&rig, 0x0046, &[0x80; 20]));
        assert!(!rig.proxy.filter_windows_acl(&[]));
        assert!(rig.sent().is_empty());
    }
}
