//! HD voice (experimental, `HciProxy.Voice.cs`): for AirPods with HD voice on and Windows'
//! Hands-Free off, the service is their Hands-Free audio gateway and runs the voice link (eSCO)
//! itself, hidden from Windows, so the app gets the voice codecs the AirPods offer (Apple's LC3 and
//! AAC-ELD ones too) and processes the mic like the AAP stream.

// The engine (ported later) calls this API.
#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::Ordering;

use wair_ipc::aap as msg;

use super::proxy::{
    AapChannel, CommandSender, Core, DeclineStep, HandsFreeDecline, HciProxy, Link, RFCOMM_PSM, State, Timer, channel_link, find_link, hex,
    read_address, u16_at,
};
use crate::hfp_ag::{AgEvent, HandsFreeAg};
use crate::rfcomm;

/// What the radio link needs to stream a voice link of ours: its SCO handle and packet shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceLinkInfo {
    pub handle: u16,
    pub tx_length: u16,
    pub transparent: bool,
}

/// One eSCO setup to try: HFP codec and the Setup_Synchronous_Connection parameters for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VoiceAttempt {
    pub(crate) codec: i32,
    pub(crate) bandwidth: u32,
    pub(crate) max_latency: u16,
    pub(crate) voice_setting: u16,
    pub(crate) retransmission: u8,
    pub(crate) packet_types: u16,
}

const fn attempt(codec: i32, bandwidth: u32, max_latency: u16, voice_setting: u16, retransmission: u8, packet_types: u16) -> VoiceAttempt {
    VoiceAttempt { codec, bandwidth, max_latency, voice_setting, retransmission, packet_types }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VoiceStep {
    /// +BCS sent, waiting for the AirPods' AT+BCS.
    Selecting,
    /// Setup_Synchronous_Connection sent.
    Setting,
    /// The link is up; waiting for its first voice data.
    Checking,
    Up,
    /// Disconnect sent.
    Stopping,
}

/// Our voice link on an ACL link, for the app channel that asked for it.
pub(crate) struct VoiceLink {
    /// Tells this voice link from a later one on the same link.
    pub(crate) id: u64,
    pub(crate) owner: Arc<AapChannel>,
    pub(crate) attempts: Vec<VoiceAttempt>,
    pub(crate) index: usize,
    pub(crate) step: VoiceStep,
    pub(crate) handle: i32,
    pub(crate) slots: u8,
    pub(crate) rx_length: u16,
    pub(crate) tx_length: u16,
    /// Bumped on every step, so a timer of an earlier step does nothing.
    pub(crate) generation: u32,
    /// The app stopped it while a setup was in flight.
    pub(crate) stop_wanted: bool,
    /// Our Disconnect was sent to try the next attempt, not to stop.
    pub(crate) retrying: bool,
    /// Waiting for the AirPods to suspend Windows' A2DP stream before the first attempt.
    pub(crate) waiting_for_a2dp: bool,
}

impl VoiceLink {
    fn new(id: u64, owner: Arc<AapChannel>, attempts: Vec<VoiceAttempt>) -> Self {
        Self {
            id,
            owner,
            attempts,
            index: 0,
            step: VoiceStep::Selecting,
            handle: -1,
            slots: 0,
            rx_length: 0,
            tx_length: 0,
            generation: 0,
            stop_wanted: false,
            retrying: false,
            waiting_for_a2dp: false,
        }
    }

    pub(crate) fn current(&self) -> VoiceAttempt {
        self.attempts[self.index]
    }
}

/// Codec preference and eSCO settings: latency and retransmission "don't care" with all packet
/// types let the AirPods pick the interval for Apple's codecs. A codec's later entries are tried
/// after an earlier one failed.
pub(crate) const VOICE_ATTEMPTS: [VoiceAttempt; 7] = [
    attempt(127, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // AAC-ELD (128, 129) is off until its 180-byte packets come through an adapter and its framing is known.
    // attempt(128, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(128, 0x3E80, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(129, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    // attempt(129, 0x3E80, 0xFFFF, 0x0003, 0xFF, 0x003F),
    attempt(256, 0x1F40, 0xFFFF, 0x0003, 0xFF, 0x003F),
    attempt(2, 0x1F40, 0x000D, 0x0003, 0x02, 0x0380),
    attempt(2, 0x1F40, 0x0008, 0x0003, 0x02, 0x03C8),
    attempt(1, 0x1F40, 0x000C, 0x0060, 0x02, 0x0380),
    attempt(1, 0x1F40, 0x000A, 0x0060, 0x01, 0x03C8),
    attempt(1, 0x1F40, 0xFFFF, 0x0060, 0xFF, 0x003F),
];
const CODEC_ANSWER_TIMEOUT_MS: u64 = 2000;
/// A link that carries no data (an adapter that cannot pass its packet size) is given up after this.
const FIRST_VOICE_DATA_TIMEOUT_MS: u64 = 1500;
const GATEWAY_RECHECKS_MS: [u64; 2] = [2000, 6000];
/// Never several tries a second: refused tries in a row can leave the AirPods refusing Hands-Free
/// until they are put back in their case.
const GATEWAY_RETRY_DELAYS_MS: [u64; 5] = [2000, 4000, 8000, 16000, 30000];
const GATEWAY_RECHECK_DELAY_MS: u64 = 1000;

impl HciProxy {
    /// Sets what sends our own HCI commands (opcode + length + parameters); `None` when the radio is detached.
    pub fn set_command_sender(&self, send: Option<Arc<dyn CommandSender>>) {
        let mut st = self.lock();
        st.core.send_command = send;
        self.shared.own_opcode.store(0, Ordering::SeqCst);
    }

    /// An HCI command of ours waits for its status: Windows' next command waits behind it.
    pub fn own_command_pending(&self) -> bool {
        self.shared.own_opcode.load(Ordering::SeqCst) != 0
    }

    pub fn own_command_sent(&self, opcode: u16) {
        self.shared.own_opcode.store(opcode, Ordering::SeqCst);
    }

    /// Our command could not be written to the radio: handled as refused.
    pub fn own_command_failed(&self, opcode: u16) {
        let mut st = self.lock();
        self.shared.own_opcode.store(0, Ordering::SeqCst);
        // Unspecified Error.
        st.on_own_status(opcode, 0x1F);
    }

    /// HD voice was switched for the pair: a link that is up starts or ends its Hands-Free session.
    pub fn hd_voice_changed(&self, address: u64) {
        let mut st = self.lock();
        if let Some(link) = find_link(&mut st.links, address) {
            link.gateway_retries = 0;
            link.gateway_not_before = 0;
        }
        st.check_gateway(address);
        // Windows' Hands-Free state follows the app's change a moment later.
        for delay in GATEWAY_RECHECKS_MS {
            st.core.schedule(delay, Timer::RecheckGateway { address });
        }
    }

    /// 0xF1 (start/stop), 0xF2 (downlink data) or 0xF3 (silent unit) from the app on its AAP channel.
    pub fn on_voice_message(&self, ch: &Arc<AapChannel>, message: &[u8]) {
        let Some(&kind) = message.first() else { return };
        match kind {
            msg::VOICE_CONTROL if message.len() >= 2 => {
                let mut st = self.lock();
                let State { links, core } = &mut *st;
                // The channel's link is gone: nothing to start or stop on it.
                let Some(link) = channel_link(links, ch) else { return };
                if message[1] != 0 {
                    core.start_voice(link, ch);
                } else if link.voice.as_ref().is_some_and(|v| Arc::ptr_eq(&v.owner, ch)) {
                    core.stop_voice(link, "the app stopped it");
                } else {
                    link.voice_wanted = None;
                }
            }
            msg::VOICE_DOWNLINK => ch.add_downlink(&message[1..]),
            msg::VOICE_SILENCE => ch.set_silence(&message[1..]),
            _ => {}
        }
    }

    /// Uplink payloads of our voice link (radio link's iso thread).
    pub fn on_voice_in(&self, handle: u16, payload: &[u8]) {
        let mut st = self.lock();
        let State { links, core } = &mut *st;
        let Some(link) = core.voice_link.and_then(|h| links.get_mut(&h)) else { return };
        let address = link.address;
        let Some(v) = link.voice.as_mut() else { return };
        if v.handle != i32::from(handle) || payload.is_empty() {
            return;
        }
        if v.step == VoiceStep::Checking {
            v.step = VoiceStep::Up;
            v.generation += 1;
            log::info!(target: "hfp", "{address:012X}: voice link up, codec {}, every {} slots, {}/{} bytes", v.current().codec, v.slots, v.rx_length, v.tx_length);
            v.owner.send_voice_state(1, v.current().codec, v.slots, v.rx_length, v.tx_length);
        }
        if v.step == VoiceStep::Up {
            v.owner.send_voice_data(payload);
        }
    }

    /// The next `length` bytes to send on our voice link (radio link's iso thread).
    pub fn take_voice_out(&self, length: usize) -> Vec<u8> {
        let owner = {
            let st = self.lock();
            st.core.voice_link.and_then(|h| st.links.get(&h)).and_then(|l| l.voice.as_ref()).map(|v| v.owner.clone())
        };
        owner.map_or_else(|| vec![0; length], |o| o.take_downlink(length))
    }
}

impl State {
    /// Starts our Hands-Free session where HD voice is on and Windows' Hands-Free off, ends it where
    /// HD voice went off.
    pub(crate) fn check_gateway(&mut self, address: u64) {
        let State { links, core } = self;
        let Some(link) = find_link(links, address).filter(|l| l.aap_device) else { return };
        let wanted = (core.hd_voice_on)(address) && core.registry.hands_free_enabled(core.local_address, address) == Some(false);
        if !wanted && link.decline.as_ref().is_some_and(|d| d.gateway.is_some()) {
            log::info!(target: "hfp", "{address:012X}: HD voice off: ending our Hands-Free session");
            core.stop_voice(link, "HD voice off");
            core.close_decline(link);
            return;
        }
        if !wanted || link.decline.is_some() || !link.encrypted {
            return;
        }
        if !link.windows_rfcomm.is_empty() {
            // Rechecked once Windows' channel closed (remove_windows_rfcomm).
            log::info!(target: "hfp", "{address:012X}: HD voice: waiting for Windows' Hands-Free to close");
            return;
        }
        // The recheck scheduled for the end of the pause may fire a timer tick early.
        if core.now() + 50 < link.gateway_not_before {
            return;
        }
        let (_, channel) = core.registry.read_services(address);
        if channel == 0 {
            log::info!(target: "hfp", "{address:012X}: HD voice: no cached Hands-Free channel");
            return;
        }
        let id = core.serial();
        let cid = core.next_cid();
        link.decline = Some(HandsFreeDecline::new(id, cid, channel, Some(HandsFreeAg::new())));
        log::info!(target: "hfp", "{address:012X}: HD voice: running Hands-Free on RFCOMM channel {channel}");
        core.connect_decline(link);
    }

    pub(crate) fn voice_timeout(&mut self, handle: u16, link_id: u64, voice_id: u64, generation: u32, why: &str) {
        let State { links, core } = self;
        let Some(link) = links.get_mut(&handle).filter(|l| l.id == link_id) else { return };
        let address = link.address;
        let Some(v) = link.voice.as_mut().filter(|v| v.id == voice_id && v.generation == generation) else { return };
        log::info!(target: "hfp", "{address:012X}: codec {}: {why}", v.current().codec);
        if v.step == VoiceStep::Checking {
            // The link carries nothing (e.g. packets larger than the adapter passes): closed, then the next one.
            v.retrying = true;
            core.disconnect_voice(link);
            return;
        }
        core.next_attempt(link, false);
    }

    /// Our command's status, our link's Synchronous_Connection_Complete and Disconnection_Complete:
    /// consumed (Windows never asked for them). `None` = handled here.
    pub(crate) fn on_voice_event(&mut self, e: Vec<u8>) -> Option<Vec<u8>> {
        let answered = if e[0] == 0x0F && e.len() >= 6 {
            Some(u16_at(&e, 4))
        } else if e[0] == 0x0E && e.len() >= 6 {
            Some(u16_at(&e, 3))
        } else {
            None
        };
        let own = self.core.shared.own_opcode.load(Ordering::SeqCst);
        if own != 0 && answered == Some(own) {
            self.core.shared.own_opcode.store(0, Ordering::SeqCst);
            self.on_own_status(own, if e[0] == 0x0F { e[2] } else { e[5] });
            return None;
        }
        let State { links, core } = self;
        let Some(owner) = core.voice_link.and_then(|h| links.get_mut(&h)) else { return Some(e) };
        let address = owner.address;
        let Some(voice) = owner.voice.as_mut() else { return Some(e) };
        if e[0] == 0x2C && e.len() >= 19 && voice.step == VoiceStep::Setting && read_address(&e[5..]) == address {
            if e[2] != 0 {
                log::info!(target: "hfp", "{address:012X}: codec {}: setup failed, status 0x{:02X}", voice.current().codec, e[2]);
                core.next_attempt(owner, true);
                return None;
            }
            voice.handle = i32::from(u16_at(&e, 3) & 0x0FFF);
            voice.slots = e[12];
            voice.rx_length = u16_at(&e, 14);
            voice.tx_length = u16_at(&e, 16);
            voice.step = VoiceStep::Checking;
            voice.generation += 1;
            let generation = voice.generation;
            log::info!(
                target: "hfp",
                "{address:012X}: codec {}: eSCO 0x{:03X}, every {} slots, {}/{} bytes, air mode {}",
                voice.current().codec,
                voice.handle,
                voice.slots,
                voice.rx_length,
                voice.tx_length,
                e[18]
            );
            let info = VoiceLinkInfo { handle: voice.handle as u16, tx_length: voice.tx_length, transparent: voice.current().voice_setting == 0x0003 };
            core.voice_link_changed(Some(info));
            if voice.stop_wanted {
                core.disconnect_voice(owner);
            } else {
                let timer = Timer::VoiceTimeout { handle: owner.handle, link_id: owner.id, voice_id: voice.id, generation, why: "no voice data" };
                core.schedule(FIRST_VOICE_DATA_TIMEOUT_MS, timer);
            }
            return None;
        }
        if e[0] == 0x05 && e.len() >= 6 && e[2] == 0 && i32::from(u16_at(&e, 3) & 0x0FFF) == voice.handle {
            core.voice_link_changed(None);
            voice.handle = -1;
            if voice.retrying && !voice.stop_wanted {
                voice.retrying = false;
                core.next_attempt(owner, true);
            } else {
                core.end_voice(owner, 0, &format!("link closed, reason 0x{:02X}", e[5]));
            }
            return None;
        }
        Some(e)
    }

    pub(crate) fn on_own_status(&mut self, opcode: u16, status: u8) {
        let State { links, core } = self;
        let Some(link) = core.voice_link.and_then(|h| links.get_mut(&h)) else { return };
        let Some(v) = link.voice.as_ref() else { return };
        if status == 0 {
            return;
        }
        if opcode == 0x0428 && v.step == VoiceStep::Setting {
            log::info!(target: "hfp", "{:012X}: codec {}: setup refused at once, status 0x{status:02X}", link.address, v.current().codec);
            core.next_attempt(link, true);
        } else if opcode == 0x0406 && v.step == VoiceStep::Stopping {
            core.voice_link_changed(None);
            core.end_voice(link, 0, &format!("disconnect refused, status 0x{status:02X}"));
        }
    }
}

impl Core {
    pub(crate) fn voice_link_changed(&self, info: Option<VoiceLinkInfo>) {
        for l in &self.listeners {
            l.voice_link_changed(info);
        }
    }

    /// Our Hands-Free channel ended (declined, refused or closed): with HD voice on, ours is tried
    /// again after a pause.
    pub(crate) fn decline_ended(&mut self, link: &mut Link) {
        let Some(decline) = link.decline.take() else { return };
        let address = link.address;
        if !(self.hd_voice_on)(address) {
            return;
        }
        if decline.gateway.is_none() {
            // HD voice came on while the startup decline ran.
            self.schedule(GATEWAY_RECHECK_DELAY_MS, Timer::RecheckGateway { address });
            return;
        }
        if link.gateway_retries >= GATEWAY_RETRY_DELAYS_MS.len() {
            log::warn!(target: "hfp", "{address:012X}: HD voice: Hands-Free not set up after {} tries", GATEWAY_RETRY_DELAYS_MS.len());
            return;
        }
        let delay = GATEWAY_RETRY_DELAYS_MS[link.gateway_retries];
        link.gateway_retries += 1;
        self.hold_gateway(link, delay);
        self.schedule(delay, Timer::RecheckGateway { address });
    }

    /// Other rechecks (HD voice change, Windows' channel closing) wait for the pause too.
    fn hold_gateway(&self, link: &mut Link, delay_ms: u64) {
        link.gateway_not_before = link.gateway_not_before.max(self.now() + delay_ms);
    }

    /// Windows' own RFCOMM (Hands-Free) channels on the link: ours starts only once they are gone.
    pub(crate) fn note_windows_rfcomm(&mut self, link: &mut Link, sig: &[u8]) {
        let mut at = 0;
        while at + 4 <= sig.len() {
            let code = sig[at];
            let id = sig[at + 1];
            let length = usize::from(u16_at(sig, at + 2));
            let d = &sig[at + 4..at + 4 + length.min(sig.len() - at - 4)];
            if code == 0x02 && d.len() >= 4 {
                // A new request reusing an id or CID: what is still noted under it is a refused request's.
                let cid = u16_at(d, 2);
                if let Some(remote) = link.rfcomm_answered.iter().find(|&(_, &local)| local == cid).map(|(&remote, _)| remote) {
                    link.rfcomm_answered.remove(&remote);
                }
                if u16_at(d, 0) == RFCOMM_PSM {
                    link.rfcomm_requests.insert(id, cid);
                } else {
                    link.rfcomm_requests.remove(&id);
                }
            } else if code == 0x03 && d.len() >= 6 && u16_at(d, 4) != 1 && link.rfcomm_incoming.remove(&u16_at(d, 2)) {
                // Windows answers the AirPods' channel ("pending" comes first): DCID is Windows' end, SCID theirs.
                if u16_at(d, 4) == 0 {
                    add_windows_rfcomm(link, u16_at(d, 0));
                }
            } else if code == 0x04
                && d.len() >= 2
                && let Some(windows) = link.rfcomm_answered.remove(&u16_at(d, 0))
            {
                // Windows configures the channel the AirPods accepted: DCID is their end.
                add_windows_rfcomm(link, windows);
            } else if code == 0x06 && d.len() >= 4 {
                self.remove_windows_rfcomm(link, u16_at(d, 2));
            } else if code == 0x07 && d.len() >= 2 {
                // Windows answers the AirPods' Disconnection Request (DCID is Windows' end). Also
                // catches a request missed inbound, where only the first command of a PDU passed on
                // whole is noted.
                self.remove_windows_rfcomm(link, u16_at(d, 0));
            }
            at += 4 + length;
        }
    }

    /// One inbound L2CAP signaling command for Windows (at least 4 data bytes): the AirPods' side of Windows' RFCOMM.
    pub(crate) fn note_inbound_rfcomm(&mut self, link: &mut Link, code: u8, id: u8, d: &[u8]) {
        if d.len() < 2 {
            return;
        }
        if code == 0x03 && u16_at(d, 0) != 0 {
            // The AirPods answer Windows' request. Their result lies past the bytes seen here: the
            // channel counts once Windows configures it (refusals name no CID).
            if let Some(windows) = link.rfcomm_requests.remove(&id) {
                link.rfcomm_answered.insert(u16_at(d, 0), windows);
            }
        } else if code == 0x02 && d.len() >= 4 && u16_at(d, 0) == RFCOMM_PSM {
            link.rfcomm_incoming.insert(u16_at(d, 2));
        } else if code == 0x06 {
            self.remove_windows_rfcomm(link, u16_at(d, 0));
        }
    }

    fn remove_windows_rfcomm(&mut self, link: &mut Link, cid: u16) {
        if !link.windows_rfcomm.remove(&cid) {
            return;
        }
        log::info!(target: "hfp", "{:012X}: Windows' RFCOMM channel 0x{cid:04X} closing", link.address);
        if link.windows_rfcomm.is_empty() && (self.hd_voice_on)(link.address) {
            self.hold_gateway(link, GATEWAY_RECHECK_DELAY_MS);
            self.schedule(GATEWAY_RECHECK_DELAY_MS, Timer::RecheckGateway { address: link.address });
        }
    }

    pub(crate) fn on_gateway_data(&mut self, link: &mut Link, info: &[u8]) {
        let Some(hf) = link.decline.as_mut() else { return };
        hf.received += 1;
        let Some(ag) = hf.gateway.as_mut() else { return };
        for r in ag.feed(info) {
            log::info!(target: "hfp", "{:012X}: AT in: {}", link.address, r.command);
            self.send_gateway(link, &r.reply);
            let ag_codec = link.decline.as_ref().and_then(|d| d.gateway.as_ref()).map_or(0, |ag| ag.codec);
            match r.event {
                AgEvent::Connected => {
                    let codecs = link.decline.as_ref().and_then(|d| d.gateway.as_ref()).map(|ag| ag.codecs.clone()).unwrap_or_default();
                    log::info!(target: "hfp", "{:012X}: Hands-Free connected, codecs {}", link.address, join(&codecs));
                    if let Some(waiting) = link.voice_wanted.take() {
                        self.start_voice(link, &waiting);
                    }
                }
                AgEvent::CodecConfirmed if link.voice.as_ref().is_some_and(|v| v.step == VoiceStep::Selecting && v.current().codec == ag_codec) => {
                    self.setup_voice(link);
                }
                AgEvent::CodecRefused if link.voice.as_ref().is_some_and(|v| v.step == VoiceStep::Selecting) => {
                    log::info!(target: "hfp", "{:012X}: codec {} refused", link.address, link.voice.as_ref().map_or(0, |v| v.current().codec));
                    self.next_attempt(link, false);
                }
                _ => {}
            }
        }
    }

    /// Each reply gives back the credits of the AirPods' frames received since the last one; a reply
    /// longer than the negotiated frame size (AT+CIND=?) goes in several frames.
    fn send_gateway(&mut self, link: &mut Link, text: &[u8]) {
        for part in text.chunks(rfcomm::MAX_FRAME) {
            let Some(hf) = link.decline.as_mut() else { return };
            let credits = hf.received.min(255) as u8;
            hf.received -= i32::from(credits);
            hf.remote_credits -= 1;
            if hf.remote_credits < 0 {
                log::warn!(target: "hfp", "{:012X}: no RFCOMM credits left from the AirPods, sending anyway", link.address);
            }
            let frame = if credits > 0 { rfcomm::data_with_credits(hf.dlci, credits, part) } else { rfcomm::data(hf.dlci, part) };
            let remote = hf.remote_cid;
            self.send_l2cap(link.handle, remote, &frame);
        }
    }

    pub(crate) fn start_voice(&mut self, link: &mut Link, ch: &Arc<AapChannel>) {
        if let Some(running) = link.voice.as_mut() {
            running.stop_wanted = false;
            return;
        }
        let codecs = match link.decline.as_ref().and_then(|d| d.gateway.as_ref()) {
            Some(ag) if ag.connected => ag.codecs.clone(),
            _ => {
                // Started once Hands-Free is connected.
                link.voice_wanted = Some(ch.clone());
                log::info!(target: "hfp", "{:012X}: voice link wanted, Hands-Free not connected yet", link.address);
                return;
            }
        };
        if self.voice_link.is_some() || !self.sco_links.is_empty() {
            log::warn!(target: "hfp", "{:012X}: voice link not started: another call audio link is up", link.address);
            ch.send_voice_state(2, 0, 0, 0, 0);
            return;
        }
        // CVSD is mandatory for every Hands-Free device, the others only when the AirPods listed them.
        let attempts: Vec<VoiceAttempt> = VOICE_ATTEMPTS.iter().copied().filter(|a| a.codec == 1 || codecs.contains(&a.codec)).collect();
        let mut tried: Vec<i32> = Vec::new();
        for a in &attempts {
            if !tried.contains(&a.codec) {
                tried.push(a.codec);
            }
        }
        let id = self.serial();
        link.voice = Some(VoiceLink::new(id, ch.clone(), attempts));
        self.voice_link = Some(link.handle);
        log::info!(target: "hfp", "{:012X}: starting the voice link, trying codecs {}", link.address, join(&tried));
        if self.hold_a2dp(link) {
            if let Some(v) = link.voice.as_mut() {
                v.waiting_for_a2dp = true;
            }
            return;
        }
        self.try_attempt(link);
    }

    pub(crate) fn continue_voice_after_suspend(&mut self, link: &mut Link) {
        if let Some(v) = link.voice.as_mut().filter(|v| v.waiting_for_a2dp) {
            v.waiting_for_a2dp = false;
            self.try_attempt(link);
        }
    }

    fn try_attempt(&mut self, link: &mut Link) {
        let Some(v) = link.voice.as_ref() else { return };
        if v.stop_wanted {
            self.end_voice(link, 0, "stopped");
            return;
        }
        if v.index >= v.attempts.len() {
            self.end_voice(link, 2, "no codec worked");
            return;
        }
        let ag_codec = match link.decline.as_ref() {
            Some(hf) if hf.step == DeclineStep::Open && hf.gateway.is_some() => hf.gateway.as_ref().map_or(0, |ag| ag.codec),
            _ => {
                self.end_voice(link, 2, "Hands-Free closed");
                return;
            }
        };
        let a = v.current();
        if ag_codec == a.codec && v.index > 0 && v.attempts[v.index - 1].codec == a.codec {
            self.setup_voice(link);
            return;
        }
        let Some(v) = link.voice.as_mut() else { return };
        v.step = VoiceStep::Selecting;
        v.generation += 1;
        let timer = Timer::VoiceTimeout { handle: link.handle, link_id: link.id, voice_id: v.id, generation: v.generation, why: "no codec answer" };
        log::info!(target: "hfp", "{:012X}: selecting codec {}", link.address, a.codec);
        let Some(text) = link.decline.as_mut().and_then(|d| d.gateway.as_mut()).map(|ag| ag.select_codec(a.codec)) else { return };
        self.send_gateway(link, &text);
        self.schedule(CODEC_ANSWER_TIMEOUT_MS, timer);
    }

    fn setup_voice(&mut self, link: &mut Link) {
        let Some(v) = link.voice.as_mut() else { return };
        let a = v.current();
        v.step = VoiceStep::Setting;
        v.generation += 1;
        let mut command = vec![0x28, 0x04, 17];
        command.extend_from_slice(&link.handle.to_le_bytes());
        command.extend_from_slice(&a.bandwidth.to_le_bytes());
        command.extend_from_slice(&a.bandwidth.to_le_bytes());
        command.extend_from_slice(&a.max_latency.to_le_bytes());
        command.extend_from_slice(&a.voice_setting.to_le_bytes());
        command.push(a.retransmission);
        command.extend_from_slice(&a.packet_types.to_le_bytes());
        log::info!(target: "hfp", "{:012X}: voice link setup, codec {}: {}", link.address, a.codec, hex(&command[3..]));
        self.send_own_command(command);
    }

    fn send_own_command(&self, command: Vec<u8>) {
        if let Some(send) = &self.send_command {
            send.send_command(command);
        }
    }

    /// Moves to the next attempt: the same codec's next settings, or (`same_codec` false) the next codec.
    pub(crate) fn next_attempt(&mut self, link: &mut Link, same_codec: bool) {
        let Some(v) = link.voice.as_mut() else { return };
        if v.index < v.attempts.len() {
            let codec = v.current().codec;
            v.index += 1;
            if !same_codec {
                while v.index < v.attempts.len() && v.attempts[v.index].codec == codec {
                    v.index += 1;
                }
            }
        }
        self.try_attempt(link);
    }

    pub(crate) fn disconnect_voice(&mut self, link: &mut Link) {
        let Some(v) = link.voice.as_mut() else { return };
        v.step = VoiceStep::Stopping;
        v.generation += 1;
        let [h0, h1] = (v.handle as u16).to_le_bytes();
        self.send_own_command(vec![0x06, 0x04, 3, h0, h1, 0x13]);
    }

    pub(crate) fn stop_voice(&mut self, link: &mut Link, why: &str) {
        link.voice_wanted = None;
        let Some(v) = link.voice.as_mut() else { return };
        log::info!(target: "hfp", "{:012X}: stopping the voice link ({why})", link.address);
        match v.step {
            VoiceStep::Checking | VoiceStep::Up => {
                v.retrying = false;
                self.disconnect_voice(link);
            }
            VoiceStep::Setting => v.stop_wanted = true,
            // A retry's Disconnect is in flight: the link ends once it is down instead of trying the next.
            VoiceStep::Stopping => v.retrying = false,
            VoiceStep::Selecting => self.end_voice(link, 0, why),
        }
    }

    pub(crate) fn end_voice(&mut self, link: &mut Link, state: u8, why: &str) {
        let Some(v) = link.voice.take() else { return };
        if self.voice_link == Some(link.handle) {
            self.voice_link = None;
        }
        if link.alive {
            self.release_a2dp(link);
        } else {
            link.a2dp_held = false;
        }
        log::info!(target: "hfp", "{:012X}: voice link {} ({why})", link.address, if state == 2 { "failed" } else { "down" });
        let codec = if v.index < v.attempts.len() { v.current().codec } else { 0 };
        v.owner.send_voice_state(state, codec, 0, 0, 0);
    }

    pub(crate) fn end_voice_on_link_loss(&mut self, link: &mut Link) {
        link.voice_wanted = None;
        if let Some(v) = link.voice.as_ref() {
            if v.handle >= 0 {
                self.voice_link_changed(None);
            }
            self.end_voice(link, 0, "ACL link lost");
        }
    }
}

fn add_windows_rfcomm(link: &mut Link, cid: u16) {
    link.windows_rfcomm.insert(cid);
    log::info!(target: "hfp", "{:012X}: Windows' RFCOMM channel 0x{cid:04X} open", link.address);
}

fn join(codecs: &[i32]) -> String {
    codecs.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
}

/// Our Hands-Free gateway brought up against fake AirPods.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::super::proxy::AapChannel;
    use super::super::proxy::testing::*;
    use crate::rfcomm;

    /// The AirPods' end of our Hands-Free RFCOMM channel, and ours.
    pub(crate) const HF_REMOTE: u16 = 0x0050;
    pub(crate) const HF_LOCAL: u16 = 0x7F40;

    /// An AT command from the AirPods on DLC 6 (giving one credit): the frames we sent back.
    pub(crate) fn at(rig: &Rig, line: &str) -> Vec<Vec<u8>> {
        rig.l2cap_in(HF_LOCAL, &rf(6, rfcomm::UIH, format!("{line}\r").as_bytes(), Some(1)));
        rig.sent()
            .into_iter()
            .map(|(_, cid, p)| {
                assert_eq!(cid, HF_REMOTE);
                p
            })
            .collect()
    }

    /// HD voice on, Hands-Free off in Windows: our RFCOMM channel (DLC 6, 5 credits) open, then the app's AAP channel.
    pub(crate) fn gateway_open(rig: &Rig) -> Arc<AapChannel> {
        rig.hd.store(true, Ordering::SeqCst);
        rig.airpods_with_hands_free_off();
        rig.connect();
        rig.encrypt();
        rig.signal_in(0x03, 0xC0, &[0x50, 0x00, 0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        rig.signal_in(0x04, 0x09, &[0x40, 0x7F, 0x00, 0x00]);
        rig.signal_in(0x05, 0xC1, &[0x40, 0x7F, 0x00, 0x00, 0x00, 0x00]);
        rig.l2cap_in(HF_LOCAL, &rf(0, rfcomm::UA, &[], None));
        rig.l2cap_in(HF_LOCAL, &rf(0, rfcomm::UIH, &[0x81, 0x11, 0x06, 0xE0, 0x07, 0x00, 0x7F, 0x00, 0x00, 0x05], None));
        rig.l2cap_in(HF_LOCAL, &rf(6, rfcomm::UA, &[], None));
        rig.sent();
        let ch = rig.open_aap();
        rig.windows_events();
        ch
    }

    /// The service level connection, the AirPods offering CVSD, mSBC and Apple's codec 127.
    pub(crate) fn service_level(rig: &Rig) {
        for line in ["AT+BRSF=959", "AT+BAC=1,2,127", "AT+CIND=?", "AT+CIND?", "AT+CMER=3,0,0,1"] {
            assert!(!at(rig, line).is_empty(), "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::super::proxy::testing::*;
    use super::testing::*;
    use super::*;
    use wair_ipc::aap::{FromService, VoiceLinkState};

    fn state(state: VoiceLinkState, codec: u16, interval: u8, packet_in: u16, packet_out: u16) -> Vec<u8> {
        FromService::VoiceState(msg::VoiceLink { state, codec, interval, packet_in, packet_out }).encode()
    }

    fn setup(latency: u16, setting: u16, retransmission: u8, types: u16) -> Vec<u8> {
        let mut c = vec![0x28, 0x04, 17, 0x0B, 0x00, 0x40, 0x1F, 0x00, 0x00, 0x40, 0x1F, 0x00, 0x00];
        c.extend_from_slice(&latency.to_le_bytes());
        c.extend_from_slice(&setting.to_le_bytes());
        c.push(retransmission);
        c.extend_from_slice(&types.to_le_bytes());
        c
    }

    /// Synchronous_Connection_Complete for the AirPods: eSCO every 12 slots, 60/60 bytes, transparent.
    fn sync_complete(status: u8, handle: u16) -> Vec<u8> {
        let mut p = vec![status];
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(&ADDR);
        p.extend_from_slice(&[0x02, 0x0C, 0x02, 0x3C, 0x00, 0x3C, 0x00, 0x03]);
        p
    }

    fn ok() -> Vec<u8> {
        rfcomm::data_with_credits(6, 1, b"\r\nOK\r\n")
    }

    #[test]
    fn hd_voice_gateway_codec_esco_data_and_stop() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        // Asked before Hands-Free is connected: started once it is.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        assert!(rig.sent().is_empty());
        assert_eq!(at(&rig, "AT+BRSF=959"), [rfcomm::data_with_credits(6, 1, b"\r\n+BRSF: 2560\r\n\r\nOK\r\n")]);
        assert_eq!(at(&rig, "AT+BAC=1,2,127"), [ok()]);
        // Longer than N1: two frames, the credit in the first.
        let cind = at(&rig, "AT+CIND=?");
        assert_eq!(cind.len(), 2);
        assert_eq!((rfcomm::credits(&cind[0]), rfcomm::credits(&cind[1])), (1, 0));
        assert_eq!(rfcomm::try_parse(&cind[0]).unwrap().info.len(), rfcomm::MAX_FRAME);
        let text: Vec<u8> = cind.iter().flat_map(|f| rfcomm::try_parse(f).unwrap().info.to_vec()).collect();
        assert!(text.starts_with(b"\r\n+CIND: (\"service\",(0,1))") && text.ends_with(b"\r\n\r\nOK\r\n"));
        assert_eq!(at(&rig, "AT+CIND?"), [rfcomm::data_with_credits(6, 1, b"\r\n+CIND: 1,0,0,0,5,0,5\r\n\r\nOK\r\n")]);
        // Connected: the waiting voice link selects its first codec, Apple's 127.
        assert_eq!(at(&rig, "AT+CMER=3,0,0,1"), [ok(), rfcomm::data(6, b"\r\n+BCS: 127\r\n")]);
        assert_eq!(at(&rig, "AT+CHLD=?"), [rfcomm::data_with_credits(6, 1, b"\r\n+CHLD: (0,1,2)\r\n\r\nOK\r\n")]);
        assert_eq!(at(&rig, "AT+BVRA=1"), [rfcomm::data_with_credits(6, 1, b"\r\nERROR\r\n")]);
        // Confirmed: eSCO setup for codec 127 (latency and retransmission don't care, all packet types).
        assert_eq!(at(&rig, "AT+BCS=127"), [ok()]);
        assert_eq!(rig.commands(), [setup(0xFFFF, 0x0003, 0xFF, 0x003F)]);
        // Its status is ours: consumed.
        rig.proxy.own_command_sent(0x0428);
        assert!(rig.proxy.own_command_pending());
        rig.feed_event(0x0F, &[0x00, 0x01, 0x28, 0x04]);
        assert!(!rig.proxy.own_command_pending());
        // The link comes up: the radio is told, Windows is not.
        rig.feed_event(0x2C, &sync_complete(0x00, 0x0102));
        assert_eq!(*rig.events.voice.lock().unwrap(), [Some(VoiceLinkInfo { handle: 0x0102, tx_length: 60, transparent: true })]);
        assert!(rig.windows_events().is_empty());
        assert!(!rig.proxy.call_audio_active());
        assert!(messages(&ch).is_empty(), "not up before its first data");
        rig.proxy.on_voice_in(0x0999, &[4]);
        rig.proxy.on_voice_in(0x0102, &[1, 2, 3]);
        assert_eq!(messages(&ch), [state(VoiceLinkState::Up, 127, 12, 60, 60), vec![msg::VOICE_DATA, 1, 2, 3]]);
        // The first-data timeout does nothing now.
        rig.advance(1500);
        assert!(rig.commands().is_empty());
        // Downlink: zeros until the app sends; its units get our sequence numbers.
        assert_eq!(rig.proxy.take_voice_out(4), [0; 4]);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_DOWNLINK, 0xEE, 2, 9, 9]);
        assert_eq!(rig.proxy.take_voice_out(4), [0, 2, 9, 9]);
        // The app stops it: Disconnect, its events consumed.
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert_eq!(rig.commands(), [vec![0x06, 0x04, 0x03, 0x02, 0x01, 0x13]]);
        rig.proxy.own_command_sent(0x0406);
        rig.feed_event(0x0F, &[0x00, 0x01, 0x06, 0x04]);
        rig.feed_event(0x05, &[0x00, 0x02, 0x01, 0x16]);
        assert!(rig.windows_events().is_empty());
        assert_eq!(rig.events.voice.lock().unwrap().last(), Some(&None));
        assert_eq!(messages(&ch), [state(VoiceLinkState::Down, 127, 0, 0, 0)]);
        assert_eq!(rig.proxy.take_voice_out(2), [0, 0]);
        // Hands-Free stays up for the next one.
        assert!(rig.sent().is_empty());
    }

    #[test]
    fn refused_codecs_and_failed_setups_fall_back() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        assert_eq!(rig.sent()[0].2, rfcomm::data(6, b"\r\n+BCS: 127\r\n"));
        // Another codec answered: refused, mSBC next.
        assert_eq!(at(&rig, "AT+BCS=2"), [rfcomm::data_with_credits(6, 1, b"\r\nERROR\r\n"), rfcomm::data(6, b"\r\n+BCS: 2\r\n")]);
        assert_eq!(at(&rig, "AT+BCS=2"), [ok()]);
        assert_eq!(rig.commands(), [setup(0x000D, 0x0003, 0x02, 0x0380)]);
        // Setup failed: mSBC's next settings, without asking the AirPods again.
        rig.feed_event(0x2C, &sync_complete(0x1A, 0x0000));
        assert!(rig.windows_events().is_empty());
        assert_eq!(rig.commands(), [setup(0x0008, 0x0003, 0x02, 0x03C8)]);
        assert!(rig.sent().is_empty());
        // Refused at once: CVSD next.
        rig.proxy.own_command_sent(0x0428);
        rig.feed_event(0x0F, &[0x0D, 0x01, 0x28, 0x04]);
        assert!(rig.windows_events().is_empty());
        assert_eq!(rig.sent()[0].2, rfcomm::data(6, b"\r\n+BCS: 1\r\n"));
        // No answer in 2 s: no codec left.
        rig.advance(1999);
        assert!(messages(&ch).is_empty());
        rig.advance(1);
        assert_eq!(messages(&ch), [state(VoiceLinkState::Failed, 0, 0, 0, 0)]);
        assert!(rig.commands().is_empty());
        assert!(rig.events.voice.lock().unwrap().is_empty());
    }

    #[test]
    fn a_link_without_data_is_closed_and_the_next_codec_tried() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        rig.sent();
        at(&rig, "AT+BCS=127");
        rig.commands();
        rig.feed_event(0x2C, &sync_complete(0x00, 0x0102));
        rig.advance(1499);
        assert!(rig.commands().is_empty());
        rig.advance(1);
        assert_eq!(rig.commands(), [vec![0x06, 0x04, 0x03, 0x02, 0x01, 0x13]]);
        rig.feed_event(0x05, &[0x00, 0x02, 0x01, 0x16]);
        assert_eq!(*rig.events.voice.lock().unwrap(), [Some(VoiceLinkInfo { handle: 0x0102, tx_length: 60, transparent: true }), None]);
        assert_eq!(rig.sent()[0].2, rfcomm::data(6, b"\r\n+BCS: 2\r\n"));
        assert!(messages(&ch).is_empty());
    }

    #[test]
    fn stop_during_setup_closes_the_link_once_up() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        rig.sent();
        at(&rig, "AT+BCS=127");
        rig.commands();
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 0]);
        assert!(rig.commands().is_empty());
        rig.feed_event(0x2C, &sync_complete(0x00, 0x0102));
        assert_eq!(rig.commands(), [vec![0x06, 0x04, 0x03, 0x02, 0x01, 0x13]]);
        rig.feed_event(0x05, &[0x00, 0x02, 0x01, 0x16]);
        assert_eq!(messages(&ch), [state(VoiceLinkState::Down, 127, 0, 0, 0)]);
    }

    #[test]
    fn another_call_audio_link_fails_the_voice_link() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        // Windows' own SCO link is up.
        rig.feed_event(0x2C, &sync_complete(0x00, 0x0103));
        assert!(rig.proxy.call_audio_active());
        messages(&ch);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        assert_eq!(messages(&ch), [state(VoiceLinkState::Failed, 0, 0, 0, 0)]);
        assert!(rig.sent().is_empty());
    }

    #[test]
    fn link_loss_ends_the_voice_link() {
        let rig = Rig::new();
        let ch = gateway_open(&rig);
        service_level(&rig);
        rig.proxy.on_voice_message(&ch, &[msg::VOICE_CONTROL, 1]);
        at(&rig, "AT+BCS=127");
        rig.feed_event(0x2C, &sync_complete(0x00, 0x0102));
        rig.proxy.on_voice_in(0x0102, &[1]);
        messages(&ch);
        rig.disconnect(HANDLE);
        assert_eq!(rig.events.voice.lock().unwrap().last(), Some(&None));
        let m = messages(&ch);
        assert!(m.contains(&state(VoiceLinkState::Down, 127, 0, 0, 0)), "{m:02X?}");
        assert_eq!(FromService::decode(m.last().unwrap()).unwrap(), FromService::Ended(wair_ipc::error::NOT_CONNECTED));
        assert_eq!(rig.proxy.take_voice_out(3), [0, 0, 0]);
    }

    #[test]
    fn hd_voice_off_closes_our_hands_free_and_refusals_are_retried_later() {
        let rig = Rig::new();
        let _ch = gateway_open(&rig);
        service_level(&rig);
        rig.hd.store(false, Ordering::SeqCst);
        rig.proxy.hd_voice_changed(ADDRESS);
        assert_eq!(rig.sent_signals(), [(0x06, 0xC4, vec![0x50, 0x00, 0x40, 0x7F])]);
        rig.signal_in(0x07, 0xC4, &[0x50, 0x00, 0x40, 0x7F]);
        // The rechecks after the change find nothing to do.
        rig.advance(6000);
        assert!(rig.sent().is_empty());
        // HD voice on again: a new channel from the next CID.
        rig.hd.store(true, Ordering::SeqCst);
        rig.proxy.hd_voice_changed(ADDRESS);
        assert_eq!(rig.sent_signals(), [(0x02, 0xC5, vec![0x03, 0x00, 0x42, 0x7F])]);
        // Refused: tried again after 2 s.
        rig.signal_in(0x03, 0xC5, &[0x00, 0x00, 0x42, 0x7F, 0x04, 0x00, 0x00, 0x00]);
        rig.advance(1999);
        assert!(rig.sent().is_empty());
        rig.advance(1);
        assert_eq!(rig.sent_signals(), [(0x02, 0xC6, vec![0x03, 0x00, 0x43, 0x7F])]);
        // Refused again: 4 s this time.
        rig.signal_in(0x03, 0xC6, &[0x00, 0x00, 0x43, 0x7F, 0x04, 0x00, 0x00, 0x00]);
        rig.advance(3999);
        assert!(rig.sent().is_empty());
        rig.advance(1);
        assert_eq!(rig.sent_signals().len(), 1);
    }

    #[test]
    fn windows_hands_free_channel_holds_ours_back() {
        let rig = Rig::new();
        rig.airpods_with_hands_free_off();
        rig.connect();
        rig.encrypt();
        // The startup decline, refused.
        rig.signal_in(0x03, 0xC0, &[0x00, 0x00, 0x40, 0x7F, 0x04, 0x00, 0x00, 0x00]);
        rig.sent();
        // Windows opens RFCOMM; the AirPods accept; Windows configures it.
        let windows = |data: Vec<u8>| assert!(!rig.proxy.filter_windows_acl(&acl(HANDLE, 0b00, &l2(0x0001, &data))));
        windows(sig(0x02, 0x07, &[0x03, 0x00, 0x70, 0x00]));
        rig.signal_in(0x03, 0x07, &[0x55, 0x00, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00]);
        windows(sig(0x04, 0x08, &[0x55, 0x00, 0x00, 0x00]));
        assert_eq!(rig.windows_acl().len(), 1);
        // HD voice on: ours waits.
        rig.hd.store(true, Ordering::SeqCst);
        rig.proxy.hd_voice_changed(ADDRESS);
        assert!(rig.sent().is_empty());
        // Windows closes it: ours a second later.
        windows(sig(0x06, 0x09, &[0x55, 0x00, 0x70, 0x00]));
        rig.advance(999);
        assert!(rig.sent().is_empty());
        rig.advance(1);
        assert_eq!(rig.sent_signals(), [(0x02, 0xC1, vec![0x03, 0x00, 0x41, 0x7F])]);
    }
}
