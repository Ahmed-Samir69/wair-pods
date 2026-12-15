//! The Hands-Free audio gateway's AT command exchange (`HandsFreeAg.cs`).

// Called by the HCI proxy, which the engine (ported later) wires in.
#![allow(dead_code)]

/// What one AT command from the AirPods changed for the Hands-Free gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgEvent {
    None,
    /// Service level connection set up: codecs may be selected now.
    Connected,
    /// The AirPods confirmed the codec of the last [`HandsFreeAg::select_codec`].
    CodecConfirmed,
    /// The AirPods confirmed another codec than asked.
    CodecRefused,
}

/// One complete command: the reply to send, what it changed, and the command as received.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgReply {
    pub reply: Vec<u8>,
    pub event: AgEvent,
    pub command: String,
}

/// Codec negotiation (bit 9) and eSCO S4 settings (bit 11); no calls, no voice recognition.
const FEATURES: u32 = 0x0A00;
const INDICATORS: &str = "(\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))";
const OK: &str = "\r\nOK\r\n";
const ERROR: &str = "\r\nERROR\r\n";

/// The Hands-Free audio gateway's side of the AT command exchange (HFP 1.8) as far as a voice link
/// needs it: features, codec list, indicators and codec selection. Calls, Siri and the like are
/// refused or acknowledged without effect.
#[derive(Debug, Default)]
pub struct HandsFreeAg {
    line: String,
    asked: i32,
    /// Codec IDs the AirPods offered with AT+BAC, in their order.
    pub codecs: Vec<i32>,
    pub connected: bool,
    /// The codec both sides confirmed last; 0 before.
    pub codec: i32,
}

impl HandsFreeAg {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds UIH data; returns the replies and the events of every complete command in it.
    pub fn feed(&mut self, data: &[u8]) -> Vec<AgReply> {
        let mut results = Vec::new();
        for &b in data {
            if b == b'\r' || b == b'\n' {
                if !self.line.is_empty() {
                    let command = self.line.trim().to_owned();
                    self.line.clear();
                    let (reply, event) = self.handle(&command);
                    results.push(AgReply { reply: reply.into_bytes(), event, command });
                }
                continue;
            }
            if self.line.chars().count() < 256 {
                self.line.push(char::from(b));
            }
        }
        results
    }

    /// The unsolicited +BCS that asks the AirPods to switch to `codec`.
    pub fn select_codec(&mut self, codec: i32) -> Vec<u8> {
        self.asked = codec;
        format!("\r\n+BCS: {codec}\r\n").into_bytes()
    }

    fn handle(&mut self, command: &str) -> (String, AgEvent) {
        let upper = command.to_uppercase();
        if upper.starts_with("AT+BRSF=") {
            return (format!("\r\n+BRSF: {FEATURES}\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+BAC=") {
            self.codecs.clear();
            for id in tail(command, 7).split(',') {
                if let Some(codec) = parse_int(id) {
                    self.codecs.push(codec);
                }
            }
            return (OK.into(), AgEvent::None);
        }
        if upper == "AT+CIND=?" {
            return (format!("\r\n+CIND: {INDICATORS}\r\n{OK}"), AgEvent::None);
        }
        if upper == "AT+CIND?" {
            return (format!("\r\n+CIND: 1,0,0,0,5,0,5\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+CMER=") {
            // Without three-way calling the service level connection is up once indicator reporting is set.
            self.connected = true;
            return (OK.into(), AgEvent::Connected);
        }
        if upper == "AT+CHLD=?" {
            return (format!("\r\n+CHLD: (0,1,2)\r\n{OK}"), AgEvent::None);
        }
        if upper.starts_with("AT+BCS=") {
            if let Some(codec) = parse_int(tail(command, 7))
                && codec == self.asked
                && self.asked != 0
            {
                self.codec = codec;
                return (OK.into(), AgEvent::CodecConfirmed);
            }
            return (ERROR.into(), AgEvent::CodecRefused);
        }
        if upper.starts_with("AT+BVRA") || upper.starts_with("ATD") || upper == "ATA" || upper.starts_with("AT+CHUP") {
            return (ERROR.into(), AgEvent::None);
        }
        if upper == "AT+COPS?" {
            return (format!("\r\n+COPS: 0\r\n{OK}"), AgEvent::None);
        }
        // Volume, NREC, BIA, BCC, CLCC, CNUM, XAPL, IPHONEACCEV and the like: acknowledged.
        (OK.into(), AgEvent::None)
    }
}

/// The command past its first `n` characters (C#'s `command[n..]`).
fn tail(command: &str, n: usize) -> &str {
    command.char_indices().nth(n).map_or("", |(at, _)| &command[at..])
}

/// C#'s `int.TryParse`: surrounding whitespace and a leading sign allowed.
fn parse_int(s: &str) -> Option<i32> {
    s.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(ag: &mut HandsFreeAg, line: &str) -> (String, AgEvent) {
        let r = ag.feed(format!("{line}\r").as_bytes());
        assert_eq!(r.len(), 1, "{line}");
        (String::from_utf8(r[0].reply.clone()).unwrap(), r[0].event)
    }

    #[test]
    fn service_level_connection() {
        let mut ag = HandsFreeAg::new();
        assert_eq!(one(&mut ag, "AT+BRSF=959"), ("\r\n+BRSF: 2560\r\n\r\nOK\r\n".into(), AgEvent::None));
        assert_eq!(one(&mut ag, "AT+BAC=1,2,127,256"), ("\r\nOK\r\n".into(), AgEvent::None));
        assert_eq!(ag.codecs, [1, 2, 127, 256]);
        assert_eq!(
            one(&mut ag, "AT+CIND=?").0,
            "\r\n+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0-3)),(\"callheld\",(0-2)),(\"signal\",(0-5)),(\"roam\",(0,1)),(\"battchg\",(0-5))\r\n\r\nOK\r\n"
        );
        assert_eq!(one(&mut ag, "AT+CIND?").0, "\r\n+CIND: 1,0,0,0,5,0,5\r\n\r\nOK\r\n");
        assert!(!ag.connected);
        assert_eq!(one(&mut ag, "AT+CMER=3,0,0,1"), ("\r\nOK\r\n".into(), AgEvent::Connected));
        assert!(ag.connected);
        assert_eq!(one(&mut ag, "AT+CHLD=?").0, "\r\n+CHLD: (0,1,2)\r\n\r\nOK\r\n");
    }

    #[test]
    fn codec_selection() {
        let mut ag = HandsFreeAg::new();
        // Nothing asked yet: refused.
        assert_eq!(one(&mut ag, "AT+BCS=2"), ("\r\nERROR\r\n".into(), AgEvent::CodecRefused));
        assert_eq!(ag.select_codec(127), b"\r\n+BCS: 127\r\n");
        assert_eq!(one(&mut ag, "AT+BCS=2"), ("\r\nERROR\r\n".into(), AgEvent::CodecRefused));
        assert_eq!(ag.codec, 0);
        assert_eq!(one(&mut ag, "AT+BCS=127"), ("\r\nOK\r\n".into(), AgEvent::CodecConfirmed));
        assert_eq!(ag.codec, 127);
        assert_eq!(one(&mut ag, "AT+BCS=x").1, AgEvent::CodecRefused);
    }

    #[test]
    fn refused_and_acknowledged() {
        let mut ag = HandsFreeAg::new();
        for c in ["AT+BVRA=1", "ATD123;", "ATA", "AT+CHUP"] {
            assert_eq!(one(&mut ag, c), ("\r\nERROR\r\n".into(), AgEvent::None), "{c}");
        }
        assert_eq!(one(&mut ag, "AT+COPS?").0, "\r\n+COPS: 0\r\n\r\nOK\r\n");
        for c in ["AT+VGS=10", "AT+NREC=0", "AT+BIA=0,0,0,1", "AT+XAPL=05AC-200E-0100,10", "AT+IPHONEACCEV=1,1,9", "AT+CLCC"] {
            assert_eq!(one(&mut ag, c), ("\r\nOK\r\n".into(), AgEvent::None), "{c}");
        }
    }

    #[test]
    fn lines_split_across_frames_case_and_whitespace() {
        let mut ag = HandsFreeAg::new();
        assert!(ag.feed(b"at+brsf").is_empty());
        let r = ag.feed(b"=1\r\nAT+BAC= 1 , 2,x\r\n\r\n");
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].command, "at+brsf=1");
        assert_eq!(r[0].reply, b"\r\n+BRSF: 2560\r\n\r\nOK\r\n");
        assert_eq!(ag.codecs, [1, 2]);
        // Several commands in one frame, each answered in order.
        let r = ag.feed(b"  AT+CIND?\rAT+CMER=3,0,0,1\r");
        assert_eq!(r.iter().map(|x| x.event).collect::<Vec<_>>(), [AgEvent::None, AgEvent::Connected]);
        assert_eq!(r[0].command, "AT+CIND?");
    }

    #[test]
    fn overlong_line_is_capped() {
        let mut ag = HandsFreeAg::new();
        let mut long = b"AT+VGS=".to_vec();
        long.extend(std::iter::repeat_n(b'1', 400));
        long.push(b'\r');
        let r = ag.feed(&long);
        assert_eq!(r[0].command.len(), 256);
    }
}
