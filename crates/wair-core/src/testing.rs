//! Fakes shared by the tests: AirPods behind a transport.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use wair_ipc::aap::FromService;

use crate::aap::{self, setting};
use crate::session::Transport;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

pub const IRK: [u8; 16] = [0x11; 16];
pub const ENC_KEY: [u8; 16] = [0x22; 16];

pub fn packet(opcode: u8, body: &[u8]) -> Vec<u8> { [&[0x04, 0x00, 0x04, 0x00, opcode, 0x00][..], body].concat() }
pub fn data(p: &[u8]) -> Vec<u8> { FromService::Data(p).encode() }
pub fn set(id: u8, value: u8) -> Vec<u8> { aap::setting(id, value, 0).to_vec() }

pub fn keys_reply() -> Vec<u8> {
    let mut body = vec![0x02];
    for (kind, key) in [(0x01u8, IRK), (0x04, ENC_KEY)] {
        body.extend_from_slice(&[kind, 0x00, 0x10, 0x00]);
        body.extend_from_slice(&key);
    }
    packet(0x31, &body)
}

pub type Reply = Box<dyn Fn(&[u8]) -> Vec<Vec<u8>> + Send + Sync>;

/// Answers the handshake with a battery report, the notification request with a settings
/// report (Noise Cancellation) and the keys request with keys; other writes get no answer.
pub fn airpods() -> Reply {
    Box::new(|m| {
        if m == aap::HANDSHAKE {
            vec![data(&packet(0x04, &[0x01, 0x02, 0x01, 90, 0x02, 0x01]))]
        } else if m.get(4) == Some(&0x0F) {
            vec![data(&set(setting::LISTENING_MODE, 2)), data(&set(setting::CONVERSATION_AWARENESS, 1))]
        } else if m == aap::REQUEST_KEYS {
            vec![data(&keys_reply())]
        } else {
            vec![]
        }
    })
}

pub struct FakePair {
    inbox: Mutex<(VecDeque<Vec<u8>>, bool)>,
    arrived: Condvar,
    written: Mutex<Vec<Vec<u8>>>,
    reply: Reply,
}

impl FakePair {
    pub fn new(reply: Reply) -> Arc<Self> {
        Arc::new(Self { inbox: Mutex::default(), arrived: Condvar::new(), written: Mutex::default(), reply })
    }

    pub fn send(&self, message: Vec<u8>) {
        lock(&self.inbox).0.push_back(message);
        self.arrived.notify_all();
    }

    pub fn written(&self) -> Vec<Vec<u8>> { lock(&self.written).clone() }

    /// The settings (id, value) written, in order.
    pub fn settings_written(&self) -> Vec<(u8, u8)> {
        self.written().iter().filter(|p| aap::is_setting(p)).map(|p| (p[6], p[7])).collect()
    }
}

impl Transport for FakePair {
    fn read(&self) -> io::Result<Vec<u8>> {
        let mut inbox = lock(&self.inbox);
        loop {
            if inbox.1 {
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            if let Some(m) = inbox.0.pop_front() {
                return Ok(m);
            }
            inbox = self.arrived.wait(inbox).unwrap();
        }
    }

    fn write(&self, message: &[u8], _: Duration) -> io::Result<()> {
        if lock(&self.inbox).1 {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        lock(&self.written).push(message.to_vec());
        for m in (self.reply)(message) {
            self.send(m);
        }
        Ok(())
    }

    fn cancel(&self) {
        lock(&self.inbox).1 = true;
        self.arrived.notify_all();
    }
}

/// Polls `ok` for up to 5 s.
pub fn eventually(what: &str, ok: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

// ---- heart rate ----

pub fn pb_varint(n: u64, v: u64) -> Vec<u8> { [varint(n << 3), varint(v)].concat() }
pub fn pb_bytes(n: u64, b: &[u8]) -> Vec<u8> { [varint(n << 3 | 2), varint(b.len() as u64), b.to_vec()].concat() }
fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return out;
        }
        out.push(b | 0x80);
    }
}

/// A 0x17 heart-rate frame (RTBuddy protobuf) with one reading.
pub fn heart_rate_frame(bpm: u8, confidence: u8, log_type: u64) -> Vec<u8> {
    let mut reading = [0u8; 18];
    reading[1] = bpm;
    reading[2] = confidence;
    reading[15..].copy_from_slice(&[0x20, 0x00, 0x00]);
    let command = [pb_varint(1, 84), pb_bytes(3, &reading)].concat();
    let message = [pb_varint(2, log_type), pb_bytes(4, &command)].concat();
    let mut p = packet(0x17, &[0x00, 0x00, 0x10, 0x00]);
    p.extend_from_slice(&(message.len() as u16).to_le_bytes());
    p.extend_from_slice(&message);
    p
}
