//! RFCOMM (TS 07.10 basic mode) frames as the session initiator, with credit-based flow control
//! offered in PN (`Rfcomm.cs`). The initiator sends commands and UIH frames with C/R = 1 and
//! responses with C/R = 0.

// Called by the HCI proxy, which the engine (ported later) wires in.
#![allow(dead_code)]

/// Control field without the P/F bit.
pub const SABM: u8 = 0x2F;
pub const UA: u8 = 0x63;
pub const DM: u8 = 0x0F;
pub const DISC: u8 = 0x43;
pub const UIH: u8 = 0xEF;
/// Multiplexer message type of Parameter Negotiation (first byte of a DLC 0 UIH frame, >> 2).
pub const PN_TYPE: u8 = 0x20;
const POLL_FINAL: u8 = 0x10;
/// Credits PN gives the AirPods for the DLC; a Hands-Free session gives more back as their frames arrive.
const INITIAL_CREDITS: u8 = 7;
/// N1 offered in PN: the longest information field a frame may carry.
pub const MAX_FRAME: usize = 127;

/// SABM or DISC with P set.
pub fn command(dlci: u8, control: u8) -> Vec<u8> {
    frame((dlci << 2) | 0x03, control | POLL_FINAL, &[], 3)
}

/// UA or DM with F set.
pub fn response(dlci: u8, control: u8) -> Vec<u8> {
    frame((dlci << 2) | 0x01, control | POLL_FINAL, &[], 3)
}

/// UIH frame; its FCS covers address and control only.
pub fn data(dlci: u8, info: &[u8]) -> Vec<u8> {
    frame((dlci << 2) | 0x03, UIH, info, 2)
}

/// UIH frame with P/F set: a credit byte before the data gives the peer that many more frames.
pub fn data_with_credits(dlci: u8, credits: u8, info: &[u8]) -> Vec<u8> {
    let plain = frame((dlci << 2) | 0x03, UIH | POLL_FINAL, info, 2);
    let header = plain.len() - info.len() - 1;
    let mut f = Vec::with_capacity(plain.len() + 1);
    f.extend_from_slice(&plain[..header]);
    f.push(credits);
    f.extend_from_slice(info);
    f.push(plain[plain.len() - 1]);
    f
}

/// Credits a UIH frame with P/F set gives (0 for any other frame).
pub fn credits(frame: &[u8]) -> u8 {
    if frame.len() < 4 || (frame[1] & !POLL_FINAL) != UIH || (frame[1] & POLL_FINAL) == 0 {
        return 0;
    }
    let at = if (frame[2] & 1) != 0 { 3 } else { 4 };
    frame.get(at).copied().unwrap_or(0)
}

/// Modem Status command on DLC 0 for `dlci`: RTC, RTR and DV set.
pub fn modem_status(dlci: u8) -> Vec<u8> {
    data(0, &[0xE3, 0x05, (dlci << 2) | 0x03, 0x8D])
}

/// Parameter Negotiation command on DLC 0 for `dlci`: UIH frames, credit-based flow control
/// (CL 0xF), priority 7, N1 127, [`INITIAL_CREDITS`] credits for the AirPods.
pub fn parameter_negotiation(dlci: u8) -> Vec<u8> {
    data(0, &[(PN_TYPE << 2) | 0x03, 0x11, dlci, 0xF0, 0x07, 0x00, MAX_FRAME as u8, 0x00, 0x00, INITIAL_CREDITS])
}

/// One parsed frame: `control` is without the P/F bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub dlci: u8,
    pub control: u8,
    pub info: &'a [u8],
}

/// Splits a frame. A UIH frame with P/F set starts with a credit byte (credit-based flow control),
/// which is skipped. The FCS is not checked (L2CAP has its own).
pub fn try_parse(frame: &[u8]) -> Option<Parsed<'_>> {
    if frame.len() < 4 {
        return None;
    }
    let dlci = frame[0] >> 2;
    let control = frame[1] & !POLL_FINAL;
    let mut length = usize::from(frame[2] >> 1);
    let mut header = 3;
    if (frame[2] & 1) == 0 {
        length |= usize::from(frame[3]) << 7;
        header = 4;
    }
    if control == UIH && (frame[1] & POLL_FINAL) != 0 {
        header += 1;
    }
    if header + length + 1 > frame.len() {
        return None;
    }
    Some(Parsed { dlci, control, info: &frame[header..header + length] })
}

fn frame(address: u8, control: u8, info: &[u8], fcs_length: usize) -> Vec<u8> {
    let header = if info.len() < 128 { 3 } else { 4 };
    let mut f = vec![0; header + info.len() + 1];
    f[0] = address;
    f[1] = control;
    if header == 3 {
        f[2] = ((info.len() << 1) | 1) as u8;
    } else {
        f[2] = (info.len() << 1) as u8;
        f[3] = (info.len() >> 7) as u8;
    }
    f[header..header + info.len()].copy_from_slice(info);
    let last = f.len() - 1;
    f[last] = fcs(&f[..fcs_length]);
    f
}

/// TS 07.10 CRC-8 (reversed polynomial 0xE0), sent as its complement.
pub fn fcs(bytes: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    for &b in bytes {
        crc ^= b;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xE0 } else { crc >> 1 };
        }
    }
    0xFF - crc
}

#[cfg(test)]
mod tests {
    use super::*;

    // Frames as they appear in public TS 07.10 / RFCOMM traces.
    #[test]
    fn known_frames() {
        assert_eq!(command(0, SABM), [0x03, 0x3F, 0x01, 0x1C]);
        assert_eq!(command(0, DISC), [0x03, 0x53, 0x01, 0xFD]);
        // A UIH frame on DLC 0 has the FCS 0x70 whatever it carries.
        assert_eq!(*data(0, &[1, 2, 3]).last().unwrap(), 0x70);
        // The responder's UA on DLC 0 (C/R = 1) checks out with its well-known FCS.
        assert_eq!(fcs(&[0x03, 0x73, 0x01]), 0xD7);
    }

    #[test]
    fn fcs_check_over_frame_and_fcs_is_constant() {
        // The receiver's check: CRC over the covered bytes plus the FCS leaves 0xCF.
        for f in [command(4, SABM), response(4, UA), response(0, DM), command(12, DISC)] {
            let mut crc: u8 = 0xFF;
            for &b in &[f[0], f[1], f[2], f[3]] {
                crc ^= b;
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xE0 } else { crc >> 1 };
                }
            }
            assert_eq!(crc, 0xCF, "{f:02X?}");
        }
    }

    #[test]
    fn commands_and_responses_address_bits() {
        // Initiator: commands C/R = 1, responses C/R = 0; EA always set; P/F set.
        let sabm = command(6, SABM);
        assert_eq!(sabm[..3], [(6 << 2) | 3, 0x3F, 0x01]);
        let ua = response(6, UA);
        assert_eq!(ua[..3], [(6 << 2) | 1, 0x73, 0x01]);
        let dm = response(6, DM);
        assert_eq!(dm[1], 0x1F);
        assert_eq!(command(6, DISC)[1], 0x53);
    }

    #[test]
    fn pn_and_msc() {
        let pn = parameter_negotiation(6);
        assert_eq!(pn[..13], [0x03, 0xEF, 0x15, 0x83, 0x11, 6, 0xF0, 0x07, 0x00, 127, 0x00, 0x00, 7]);
        assert_eq!(pn.len(), 14);
        assert_eq!(pn[13], 0x70);
        let msc = modem_status(6);
        assert_eq!(msc, [0x03, 0xEF, 0x09, 0xE3, 0x05, 0x1B, 0x8D, 0x70]);
    }

    #[test]
    fn long_frames_use_two_length_bytes() {
        let info = vec![0x41; 200];
        let f = data(6, &info);
        assert_eq!(f.len(), 4 + 200 + 1);
        assert_eq!(f[2], (200u16 << 1) as u8);
        assert_eq!(f[3], (200 >> 7) as u8);
        let p = try_parse(&f).unwrap();
        assert_eq!((p.dlci, p.control, p.info.len()), (6, UIH, 200));
        // 127 bytes still fit one length byte, 128 do not.
        assert_eq!(data(6, &[0; 127])[2], 0xFF);
        assert_eq!(data(6, &[0; 128])[2..4], [0x00, 0x01]);
    }

    #[test]
    fn credits_frames() {
        let f = data_with_credits(6, 5, b"OK");
        assert_eq!(f, [0x1B, 0xFF, 0x05, 0x05, b'O', b'K', fcs(&[0x1B, 0xFF])]);
        assert_eq!(credits(&f), 5);
        let p = try_parse(&f).unwrap();
        assert_eq!((p.dlci, p.control, p.info), (6, UIH, &b"OK"[..]));
        // Without P/F: no credit byte, no credits.
        let plain = data(6, b"OK");
        assert_eq!(credits(&plain), 0);
        assert_eq!(try_parse(&plain).unwrap().info, b"OK");
        // Credits only from UIH.
        assert_eq!(credits(&response(6, UA)), 0);
        // A credits-only frame (no data) from the peer.
        let only = [0x19, 0xFF, 0x01, 0x21, 0x00];
        assert_eq!(credits(&only), 0x21);
        assert!(try_parse(&only).unwrap().info.is_empty());
    }

    #[test]
    fn parse_rejects_short_and_truncated() {
        assert!(try_parse(&[0x03, 0x3F, 0x01]).is_none());
        // Says 3 bytes of info, has 1.
        assert!(try_parse(&[0x1B, 0xEF, 0x07, 0x41, 0x00]).is_none());
        let ua = response(0, UA);
        let p = try_parse(&ua).unwrap();
        assert_eq!((p.dlci, p.control), (0, UA));
    }
}
