//! The USB/IP wire format and server (`UsbIp.cs`): big-endian, 48-byte URB headers shared by the
//! radio and the mic, and a server on 127.0.0.1 (random port) for usbip-win2's virtual host
//! controller.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::windows::io::{AsRawHandle, AsRawSocket};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::ptr;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_CONNECTIONS,
};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

use crate::winusb::IsoResult;

pub(crate) const CMD_SUBMIT: u32 = 1;
pub(crate) const CMD_UNLINK: u32 = 2;
pub(crate) const RET_SUBMIT: u32 = 3;
pub(crate) const RET_UNLINK: u32 = 4;
pub(crate) const NO_ISO: u32 = 0xFFFF_FFFF;
pub(crate) const ECONNRESET: i32 = -104;
pub(crate) const EPIPE: i32 = -32;
pub(crate) const EPROTO: i32 = -71;
pub(crate) const EOVERFLOW: i32 = -75;
pub(crate) const EXDEV: i32 = -18;
pub(crate) const ETIMEDOUT: i32 = -110;

/// Big-endian u32 at `offset`.
pub(crate) fn u32_at(b: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([b[offset], b[offset + 1], b[offset + 2], b[offset + 3]])
}

/// Writes a big-endian u32 at `offset`.
pub(crate) fn put_u32(b: &mut [u8], offset: usize, value: u32) {
    b[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// Ends a USB/IP connection and the read blocked on it on another thread (C#'s `TcpClient.Dispose`):
/// on Windows a shutdown alone fails only the reads that start after it.
pub(crate) fn close(stream: &TcpStream) {
    let _ = stream.shutdown(Shutdown::Both);
    // SAFETY: cancels the pending I/O of a socket `stream` keeps open.
    unsafe { CancelIoEx(stream.as_raw_socket() as HANDLE, ptr::null()) };
}

fn put_i32(b: &mut [u8], offset: usize, value: i32) {
    b[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

/// USB string descriptor 0: the supported languages, English (US) only.
pub(crate) const ENGLISH_LANGUAGES: [u8; 4] = [4, 0x03, 0x09, 0x04];

/// A USB string descriptor (UTF-16LE).
pub(crate) fn string_descriptor(s: &str) -> Vec<u8> {
    let mut d = vec![0u8, 0x03];
    d.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
    d[0] = d.len() as u8;
    d
}

/// Win32 error of a WinUSB transfer -> Linux errno for RET_SUBMIT.
pub(crate) fn errno(win32: i32) -> i32 {
    match win32 {
        995 => ECONNRESET,
        31 => EPIPE,
        121 => ETIMEDOUT,
        _ => EPROTO,
    }
}

fn ascii(s: &str) -> impl Iterator<Item = u8> + '_ {
    s.chars().map(|c| if c.is_ascii() { c as u8 } else { b'?' })
}

/// `usbip_usb_device` (312 bytes) for an import reply.
pub(crate) fn device_info(bus_id: &str, device: &[u8], config: &[u8], speed: u32) -> Vec<u8> {
    let mut b = vec![0u8; 312];
    let path = format!("/sys/devices/platform/wpods/{bus_id}");
    for (dst, src) in b[..256].iter_mut().zip(ascii(&path)) {
        *dst = src;
    }
    for (dst, src) in b[256..288].iter_mut().zip(ascii(bus_id)) {
        *dst = src;
    }
    put_u32(&mut b, 288, 1);
    put_u32(&mut b, 292, 1);
    put_u32(&mut b, 296, speed);
    b[300] = device[9];
    b[301] = device[8];
    b[302] = device[11];
    b[303] = device[10];
    b[304] = device[13];
    b[305] = device[12];
    b[306] = device[4];
    b[307] = device[5];
    b[308] = device[6];
    b[309] = config[5];
    b[310] = device[17];
    b[311] = config[4];
    b
}

/// RET_SUBMIT for a non-isochronous URB.
pub(crate) fn ret(seq: u32, status: i32, actual: u32, data: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 48 + data.len()];
    put_u32(&mut b, 0, RET_SUBMIT);
    put_u32(&mut b, 4, seq);
    put_i32(&mut b, 20, status);
    put_u32(&mut b, 24, actual);
    put_u32(&mut b, 32, NO_ISO);
    b[48..].copy_from_slice(data);
    b
}

/// RET_UNLINK.
pub(crate) fn ret_unlink_frame(seq: u32, status: i32) -> Vec<u8> {
    let mut b = vec![0u8; 48];
    put_u32(&mut b, 0, RET_UNLINK);
    put_u32(&mut b, 4, seq);
    put_i32(&mut b, 20, status);
    b
}

/// RET_SUBMIT for an isochronous URB as usbip-win2 expects it: IN data packed back to back,
/// descriptors keep the CMD_SUBMIT offsets and lengths, error_count = packets with nonzero status
/// (all of them fails the whole URB). IN packets that carry data (or failed) go to the first
/// descriptors, in order: usbip-win2 receives the packed data at the buffer's start and moves each
/// packet to its offset, so a packet reported further back leaves a copy at the start that
/// Windows' Bluetooth driver reads as one more SCO packet (every call audio frame twice: slow motion).
pub(crate) fn ret_iso(
    seq: u32,
    status: i32,
    start_frame: u32,
    cmd_descriptors: &[u8],
    packets: usize,
    is_in: bool,
    result: Option<&IsoResult>,
) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut descriptors = vec![0u8; 16 * packets];
    let mut total = 0u32;
    let mut errors = 0u32;
    let mut next = 0usize;
    for i in 0..packets {
        let offset = u32_at(cmd_descriptors, 16 * i);
        let length = u32_at(cmd_descriptors, 16 * i + 4);
        let mut actual = 0u32;
        let mut packet_status = EXDEV;
        match result {
            Some(r) if is_in => {
                // Descriptor i takes the next packet that has data or failed; the rest stay empty and successful.
                packet_status = 0;
                while next < packets && r.actual[next] <= 0 && r.status[next] == 0 {
                    next += 1;
                }
                if next < packets {
                    actual = clamp(r.actual[next], length);
                    packet_status = if r.status[next] == 0 { 0 } else { EXDEV };
                    if actual > 0 {
                        let from = r.offsets[next] as usize;
                        payload.extend_from_slice(&r.data[from..from + actual as usize]);
                    }
                    next += 1;
                }
            }
            Some(o) => {
                actual = clamp(o.actual[i], length);
                packet_status = if o.status[i] == 0 { 0 } else { EXDEV };
            }
            None => {}
        }
        if packet_status != 0 {
            errors += 1;
        }
        total = total.wrapping_add(actual);
        put_u32(&mut descriptors, 16 * i, offset);
        put_u32(&mut descriptors, 16 * i + 4, length);
        put_u32(&mut descriptors, 16 * i + 8, actual);
        put_i32(&mut descriptors, 16 * i + 12, packet_status);
    }
    let mut b = vec![0u8; 48];
    put_u32(&mut b, 0, RET_SUBMIT);
    put_u32(&mut b, 4, seq);
    put_i32(&mut b, 20, status);
    put_u32(&mut b, 24, total);
    put_u32(&mut b, 28, start_frame);
    put_u32(&mut b, 32, packets as u32);
    put_u32(&mut b, 36, errors);
    b.extend_from_slice(&payload);
    b.extend_from_slice(&descriptors);
    b
}

/// `Math.Clamp(value, 0, (int)length)`.
fn clamp(value: i32, length: u32) -> u32 {
    value.clamp(0, (length as i32).max(0)) as u32
}

const SHUTDOWN_TASK: &str = r"\USBip Detach All On Reboot Or Shutdown";
const SYSTEM_PROCESS: i64 = 4;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn usbip_exe() -> PathBuf {
    let programs = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    PathBuf::from(programs).join("USBip").join("usbip.exe")
}

fn system_directory() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    PathBuf::from(root).join("System32")
}

/// An attach in progress; `usbip_process` is 0 until usbip.exe started (read and written under
/// the server's lock).
struct Armed {
    info: Vec<u8>,
    done: SyncSender<TcpStream>,
    usbip_process: AtomicU32,
}

struct Shared {
    armed: Mutex<HashMap<String, Arc<Armed>>>,
    stop: AtomicBool,
    port: u16,
}

/// USB/IP server on 127.0.0.1 (random port) for usbip-win2's virtual host controller. An import is
/// accepted only while the service itself attaches that bus id; every other connection is refused.
/// Dropping it stops accepting.
pub(crate) struct UsbIpServer {
    shared: Arc<Shared>,
    accept: Option<JoinHandle<()>>,
}

impl UsbIpServer {
    /// Starts listening on 127.0.0.1 at a random port.
    pub(crate) fn new() -> io::Result<UsbIpServer> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        log::info!(target: "usbip", "listening on 127.0.0.1:{port}");
        let shared = Arc::new(Shared {
            armed: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
            port,
        });
        let loop_shared = shared.clone();
        let accept = thread::Builder::new()
            .name("usbip accept".into())
            .spawn(move || accept_loop(listener, loop_shared))?;
        Ok(UsbIpServer {
            shared,
            accept: Some(accept),
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.shared.port
    }

    /// usbip-win2's client (`usbip.exe`) is installed.
    pub(crate) fn client_installed() -> bool {
        usbip_exe().is_file()
    }

    /// Turns usbip-win2's shutdown task off or back on. Even if the restart is cancelled, it closes
    /// the connections but leaves the devices plugged in, and devices attached later stay dead. The
    /// service unplugs its own devices.
    pub(crate) fn set_shutdown_task(enabled: bool) -> io::Result<()> {
        run(
            &system_directory().join("schtasks.exe"),
            &format!(
                "{} usbip-win2's shutdown task",
                if enabled { "enable" } else { "disable" }
            ),
            &[
                "/Change",
                "/TN",
                SHUTDOWN_TASK,
                if enabled { "/ENABLE" } else { "/DISABLE" },
            ],
        )
    }

    /// Unplugs the virtual device on usbip-win2's `port`; closing the connection alone makes
    /// usbip-win2 keep reconnecting it.
    pub(crate) fn detach(port: i32) -> io::Result<()> {
        run(
            &usbip_exe(),
            &format!("detach port {port}"),
            &["detach", "-p", &port.to_string()],
        )
    }

    /// Cancels usbip-win2's reconnect attempts for `bus_id`: after an attach it retries lost
    /// connections on its own (from 30 s, up to 20 times; `--once` covers only the first attach),
    /// even for a device already gone.
    pub(crate) fn stop_reconnect(&self, bus_id: &str) -> io::Result<()> {
        let port = self.port().to_string();
        run(
            &usbip_exe(),
            &format!("stop reconnecting {bus_id}"),
            &[
                "-t",
                &port,
                "attach",
                "-r",
                "127.0.0.1",
                "-b",
                bus_id,
                "--stop",
            ],
        )
    }

    /// Runs usbip-win2's attach for `bus_id`; returns the connection and usbip-win2 port once the
    /// import was answered with `device_info`. Fails on error, when `cancel` is set, or after 30 s.
    pub(crate) fn attach(
        &self,
        bus_id: &str,
        device_info: Vec<u8>,
        cancel: &AtomicBool,
    ) -> io::Result<(TcpStream, i32)> {
        let (done, connected) = mpsc::sync_channel(1);
        let armed = Arc::new(Armed {
            info: device_info,
            done,
            usbip_process: AtomicU32::new(0),
        });
        self.shared
            .armed
            .lock()
            .unwrap()
            .insert(bus_id.to_owned(), armed.clone());
        let result = self.run_attach(bus_id, &armed, &connected, cancel);
        let mut map = self.shared.armed.lock().unwrap();
        if map
            .get(bus_id)
            .is_some_and(|entry| Arc::ptr_eq(entry, &armed))
        {
            map.remove(bus_id);
        }
        // Dropping `connected` closes a connection that arrived too late.
        result
    }

    fn run_attach(
        &self,
        bus_id: &str,
        armed: &Armed,
        connected: &Receiver<TcpStream>,
        cancel: &AtomicBool,
    ) -> io::Result<(TcpStream, i32)> {
        let port = self.port().to_string();
        let mut child = Command::new(usbip_exe())
            .args([
                "-t",
                &port,
                "attach",
                "-r",
                "127.0.0.1",
                "-b",
                bus_id,
                "--once",
                // usbip-win2 0.9.8's mode for small, frequent transfers (WSK receive events, not its
                // zero-copy reads). With zero-copy, a game keeping the CPU busy left gaps of up to
                // 240 ms in Windows' music while this service held each packet 1 ms at most.
                "--receive-mode",
                "low-latency",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| io::Error::other(format!("usbip.exe did not start: {e}")))?;
        {
            let _lock = self.shared.armed.lock().unwrap();
            armed.usbip_process.store(child.id(), Ordering::SeqCst);
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let output = Output::capture(&mut child);
        let code = loop {
            if let Some(status) = wait_exit(&child, Duration::from_millis(50))? {
                break status;
            }
            if let Some(e) = stopped(cancel, deadline, bus_id) {
                let _ = child.kill();
                return Err(e);
            }
        };
        let text = output.text();
        log::info!(target: "usbip", "attach {bus_id}: exit {code} {text}");
        if code != 0 {
            return Err(io::Error::other(format!(
                "usbip attach {bus_id} failed ({code}): {text}"
            )));
        }
        let client = loop {
            match connected.recv_timeout(Duration::from_millis(50)) {
                Ok(client) => break client,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(50)),
            }
            if let Some(e) = stopped(cancel, deadline, bus_id) {
                return Err(e);
            }
        };
        Ok((client, attached_port(&text)))
    }

    #[cfg(test)]
    fn arm_for_test(&self, bus_id: &str, info: Vec<u8>, process: u32) -> Receiver<TcpStream> {
        let (done, connected) = mpsc::sync_channel(1);
        let armed = Arc::new(Armed {
            info,
            done,
            usbip_process: AtomicU32::new(process),
        });
        self.shared
            .armed
            .lock()
            .unwrap()
            .insert(bus_id.to_owned(), armed);
        connected
    }
}

impl Drop for UsbIpServer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wakes the blocked accept so the loop sees the stop and closes the listener.
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, self.shared.port)),
            Duration::from_secs(1),
        );
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn stopped(cancel: &AtomicBool, deadline: Instant, bus_id: &str) -> Option<io::Error> {
    if cancel.load(Ordering::SeqCst) {
        Some(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("attach {bus_id}: cancelled"),
        ))
    } else if Instant::now() >= deadline {
        Some(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("attach {bus_id}: timed out"),
        ))
    } else {
        None
    }
}

/// The exit code once the process ended within `wait`.
fn wait_exit(child: &Child, wait: Duration) -> io::Result<Option<i32>> {
    // SAFETY: the child's process handle is valid while `child` lives.
    let r = unsafe { WaitForSingleObject(child.as_raw_handle(), wait.as_millis() as u32) };
    if r != WAIT_OBJECT_0 {
        return Ok(None);
    }
    let mut code = 0u32;
    // SAFETY: the process handle is valid and the process has ended; `code` receives its exit code.
    if unsafe { GetExitCodeProcess(child.as_raw_handle(), &mut code) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(code as i32))
}

/// Standard output and error of a child, read on their own threads.
struct Output {
    out: Option<JoinHandle<Vec<u8>>>,
    err: Option<JoinHandle<Vec<u8>>>,
}

impl Output {
    fn capture(child: &mut Child) -> Output {
        fn reader<R: Read + Send + 'static>(r: Option<R>) -> Option<JoinHandle<Vec<u8>>> {
            r.map(|mut r| {
                thread::spawn(move || {
                    let mut b = Vec::new();
                    let _ = r.read_to_end(&mut b);
                    b
                })
            })
        }
        Output {
            out: reader(child.stdout.take()),
            err: reader(child.stderr.take()),
        }
    }

    /// Output then errors, trimmed.
    fn text(self) -> String {
        let read =
            |h: Option<JoinHandle<Vec<u8>>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
        let mut all = read(self.out);
        all.extend(read(self.err));
        String::from_utf8_lossy(&all).trim().to_owned()
    }
}

/// Runs a helper program without a window and logs its exit code and output; killed after 15 s.
fn run(exe: &std::path::Path, what: &str, args: &[&str]) -> io::Result<()> {
    let mut child = Command::new(exe)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let output = Output::capture(&mut child);
    let code = match wait_exit(&child, Duration::from_millis(15000))? {
        Some(code) => code,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            -1
        }
    };
    log::info!(target: "usbip", "{what}: exit {code} {}", output.text());
    Ok(())
}

/// usbip-win2's port from its attach output ("successfully attached to port N"); 0 if not found.
fn attached_port(text: &str) -> i32 {
    text.rfind("port ")
        .and_then(|at| text[at + 5..].trim().parse().ok())
        .unwrap_or(0)
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    for client in listener.incoming() {
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let Ok(client) = client else {
            return;
        };
        let shared = shared.clone();
        let _ = thread::Builder::new()
            .name("usbip handshake".into())
            .spawn(move || handshake(client, &shared));
    }
}

/// OP_REQ_IMPORT for an armed bus id -> OP_REP_IMPORT + device info, and the connection goes to the
/// attacher. Any other connection is closed.
fn handshake(client: TcpStream, shared: &Shared) {
    match try_handshake(&client, shared) {
        // A failed send (the attach already gave up) drops, and so closes, the connection.
        Ok(Some(done)) => {
            let _ = done.try_send(client);
        }
        Ok(None) => {}
        Err(e) => log::warn!(target: "usbip", "handshake failed: {e}"),
    }
}

fn try_handshake(client: &TcpStream, shared: &Shared) -> io::Result<Option<SyncSender<TcpStream>>> {
    client.set_nodelay(true)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut s = Deadline {
        stream: client,
        deadline,
    };
    let mut op = [0u8; 8];
    s.read_exact(&mut op)?;
    let code = u16::from_be_bytes([op[2], op[3]]);
    if code != OP_REQ_IMPORT {
        log::warn!(target: "usbip", "refused op 0x{code:04X}");
        return Ok(None);
    }
    let mut bus = [0u8; 32];
    s.read_exact(&mut bus)?;
    let bus_id = bus_id_of(&bus);
    // Only usbip-win2 may import: the usbip.exe this service started, or its driver (System, which no
    // program can be). Other local programs are refused and the attach stays armed.
    let peer = peer_process(client, shared.port);
    let (entry, armed) = {
        let mut map = shared.armed.lock().unwrap();
        let entry = map.get(&bus_id).cloned();
        let armed = entry.as_ref().is_some_and(|e| {
            peer == SYSTEM_PROCESS || peer == i64::from(e.usbip_process.load(Ordering::SeqCst))
        }) && map.remove(&bus_id).is_some();
        (entry, armed)
    };
    let refused_by_process = !armed && entry.is_some();
    if refused_by_process {
        log::warn!(target: "usbip", "refused import of {bus_id} by process {peer}: not usbip-win2");
    }
    let Some(entry) = entry.filter(|_| armed) else {
        if !armed && !refused_by_process {
            log::warn!(target: "usbip", "refused import of {bus_id}: no attach in progress");
        }
        s.write_all(&op_rep_import(1))?;
        return Ok(None);
    };
    s.write_all(&op_rep_import(0))?;
    s.write_all(&entry.info)?;
    log::info!(target: "usbip", "import of {bus_id} accepted (process {peer})");
    client.set_read_timeout(None)?;
    client.set_write_timeout(None)?;
    Ok(Some(entry.done.clone()))
}

/// OP_REQ_IMPORT's op code.
const OP_REQ_IMPORT: u16 = 0x8003;

/// OP_REP_IMPORT's 8-byte header: version 1.1.1, op 0x0003, status.
fn op_rep_import(status: u32) -> [u8; 8] {
    let mut reply = [0u8; 8];
    reply[..2].copy_from_slice(&0x0111u16.to_be_bytes());
    reply[2..4].copy_from_slice(&0x0003u16.to_be_bytes());
    reply[4..].copy_from_slice(&status.to_be_bytes());
    reply
}

/// The bus id of an OP_REQ_IMPORT: ASCII, NUL-padded to 32 bytes.
fn bus_id_of(bus: &[u8; 32]) -> String {
    let text: String = bus
        .iter()
        .map(|&b| if b.is_ascii() { b as char } else { '?' })
        .collect();
    text.trim_end_matches('\0').to_owned()
}

/// Reads and writes with what is left of one overall deadline.
struct Deadline<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Deadline<'_> {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the operation was canceled",
            ));
        }
        Ok(left)
    }

    fn read_exact(&mut self, b: &mut [u8]) -> io::Result<()> {
        self.stream.set_read_timeout(Some(self.left()?))?;
        let mut s = self.stream;
        s.read_exact(b)
    }

    fn write_all(&mut self, b: &[u8]) -> io::Result<()> {
        self.stream.set_write_timeout(Some(self.left()?))?;
        let mut s = self.stream;
        s.write_all(b)
    }
}

/// The process that owns the other end of a loopback connection (-1 when not found).
fn peer_process(client: &TcpStream, server_port: u16) -> i64 {
    let Ok(remote) = client.peer_addr() else {
        return -1;
    };
    const AF_INET: u32 = 2;
    let mut size = 0u32;
    // SAFETY: a null table with size 0 only asks for the size needed.
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    let mut table = vec![0u32; (size as usize + 1024).div_ceil(4)];
    size = (table.len() * 4) as u32;
    // SAFETY: `table` holds `size` bytes, 4-byte aligned for MIB_TCPTABLE_OWNER_PID.
    let r = unsafe {
        GetExtendedTcpTable(
            table.as_mut_ptr().cast(),
            &mut size,
            0,
            AF_INET,
            TCP_TABLE_OWNER_PID_CONNECTIONS,
            0,
        )
    };
    if r != 0 {
        return -1;
    }
    find_owner(&table, remote.port(), server_port).map_or(-1, i64::from)
}

/// In a MIB_TCPTABLE_OWNER_PID (count, then rows of state, local addr, local port, remote addr,
/// remote port, pid; ports in network byte order in the low 16 bits): the pid of the connection
/// from `client_port` to `server_port`.
fn find_owner(table: &[u32], client_port: u16, server_port: u16) -> Option<u32> {
    fn net_port(value: u32) -> u16 {
        (((value & 0xFF) << 8) | ((value >> 8) & 0xFF)) as u16
    }
    let count = *table.first()? as usize;
    table[1..]
        .as_chunks::<6>()
        .0
        .iter()
        .take(count)
        .find(|row| net_port(row[2]) == client_port && net_port(row[4]) == server_port)
        .map(|row| row[5])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_descriptor() -> [u8; 18] {
        // bcdUSB 0x0200, class E0/01/01, VID 0x8087, PID 0x0026, bcdDevice 0x0002, serial index 0xE0, 1 configuration.
        [
            18, 1, 0x00, 0x02, 0xE0, 0x01, 0x01, 64, 0x87, 0x80, 0x26, 0x00, 0x02, 0x00, 1, 2,
            0xE0, 1,
        ]
    }

    #[test]
    fn device_info_layout() {
        let config = [9, 2, 0xB1, 0, 2, 1, 0, 0xE0, 50];
        let b = device_info("1-3", &device_descriptor(), &config, 3);
        assert_eq!(b.len(), 312);
        let path = b"/sys/devices/platform/wpods/1-3";
        assert_eq!(&b[..path.len()], path);
        assert!(b[path.len()..256].iter().all(|&x| x == 0));
        assert_eq!(&b[256..259], b"1-3");
        assert!(b[259..288].iter().all(|&x| x == 0));
        assert_eq!(&b[288..300], &[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 3]);
        // idVendor, idProduct, bcdDevice big-endian; class, subclass, protocol; configuration value; configurations; interfaces.
        assert_eq!(
            &b[300..312],
            &[
                0x80, 0x87, 0x00, 0x26, 0x00, 0x02, 0xE0, 0x01, 0x01, 1, 1, 2
            ]
        );
    }

    #[test]
    fn ret_submit_bytes() {
        let b = ret(0x0102_0304, EPIPE, 3, &[0xAA, 0xBB, 0xCC]);
        let mut expected = vec![0u8; 51];
        expected[..4].copy_from_slice(&[0, 0, 0, 3]);
        expected[4..8].copy_from_slice(&[1, 2, 3, 4]);
        expected[20..24].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xE0]);
        expected[24..28].copy_from_slice(&[0, 0, 0, 3]);
        expected[32..36].copy_from_slice(&[0xFF; 4]);
        expected[48..].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        assert_eq!(b, expected);
    }

    #[test]
    fn ret_unlink_bytes() {
        let b = ret_unlink_frame(7, ECONNRESET);
        let mut expected = vec![0u8; 48];
        expected[3] = 4;
        expected[7] = 7;
        expected[20..24].copy_from_slice(&(-104i32).to_be_bytes());
        assert_eq!(b, expected);
        assert_eq!(&ret_unlink_frame(9, 0)[20..24], &[0, 0, 0, 0]);
    }

    fn cmd_descriptors(lengths: &[u32]) -> Vec<u8> {
        let mut d = vec![0u8; 16 * lengths.len()];
        let mut offset = 0;
        for (i, &l) in lengths.iter().enumerate() {
            put_u32(&mut d, 16 * i, offset);
            put_u32(&mut d, 16 * i + 4, l);
            offset += l;
        }
        d
    }

    fn descriptor(b: &[u8], i: usize) -> (u32, u32, u32, i32) {
        let at = 48 + (b.len() - 48) - 16 * (u32_at(b, 32) as usize) + 16 * i;
        (
            u32_at(b, at),
            u32_at(b, at + 4),
            u32_at(b, at + 8),
            u32_at(b, at + 12) as i32,
        )
    }

    #[test]
    fn ret_iso_in_packs_data_into_first_descriptors() {
        // Three 24-byte packets; the controller filled only the second (17 bytes) and the third failed.
        let cmd = cmd_descriptors(&[24, 24, 24]);
        let mut data = vec![0u8; 72];
        for (i, x) in data[24..41].iter_mut().enumerate() {
            *x = i as u8 + 1;
        }
        let result = IsoResult {
            data,
            offsets: vec![0, 24, 48],
            actual: vec![0, 17, 0],
            status: vec![0, 0, -1],
        };
        let b = ret_iso(5, 0, 1000, &cmd, 3, true, Some(&result));
        assert_eq!(u32_at(&b, 0), RET_SUBMIT);
        assert_eq!(u32_at(&b, 4), 5);
        assert_eq!(u32_at(&b, 20), 0);
        assert_eq!(u32_at(&b, 24), 17);
        assert_eq!(u32_at(&b, 28), 1000);
        assert_eq!(u32_at(&b, 32), 3);
        assert_eq!(u32_at(&b, 36), 1);
        assert_eq!(b.len(), 48 + 17 + 48);
        assert_eq!(&b[48..65], &(1..=17).collect::<Vec<u8>>()[..]);
        assert_eq!(descriptor(&b, 0), (0, 24, 17, 0));
        assert_eq!(descriptor(&b, 1), (24, 24, 0, EXDEV));
        assert_eq!(descriptor(&b, 2), (48, 24, 0, 0));
    }

    #[test]
    fn ret_iso_in_clamps_to_requested_length() {
        let cmd = cmd_descriptors(&[4]);
        let result = IsoResult {
            data: vec![9; 8],
            offsets: vec![0],
            actual: vec![8],
            status: vec![0],
        };
        let b = ret_iso(1, 0, 0, &cmd, 1, true, Some(&result));
        assert_eq!(u32_at(&b, 24), 4);
        assert_eq!(&b[48..52], &[9; 4]);
        assert_eq!(descriptor(&b, 0), (0, 4, 4, 0));
    }

    #[test]
    fn ret_iso_out_and_failures() {
        let cmd = cmd_descriptors(&[10, 10]);
        let out = IsoResult {
            data: vec![],
            offsets: vec![0, 0],
            actual: vec![10, 12],
            status: vec![0, 0],
        };
        let b = ret_iso(2, 0, 77, &cmd, 2, false, Some(&out));
        assert_eq!(b.len(), 48 + 32);
        assert_eq!(u32_at(&b, 24), 20);
        assert_eq!(u32_at(&b, 36), 0);
        assert_eq!(descriptor(&b, 0), (0, 10, 10, 0));
        assert_eq!(descriptor(&b, 1), (10, 10, 10, 0));
        // No result: every packet fails with EXDEV.
        let failed = ret_iso(3, EPROTO, 0, &cmd, 2, true, None);
        assert_eq!(u32_at(&failed, 20) as i32, EPROTO);
        assert_eq!(u32_at(&failed, 24), 0);
        assert_eq!(u32_at(&failed, 36), 2);
        assert_eq!(descriptor(&failed, 1), (10, 10, 0, EXDEV));
    }

    #[test]
    fn small_helpers() {
        assert_eq!(
            string_descriptor("WPods"),
            vec![12, 3, b'W', 0, b'P', 0, b'o', 0, b'd', 0, b's', 0]
        );
        assert_eq!(string_descriptor(""), vec![2, 3]);
        assert_eq!(errno(995), ECONNRESET);
        assert_eq!(errno(31), EPIPE);
        assert_eq!(errno(121), ETIMEDOUT);
        assert_eq!(errno(22), EPROTO);
        assert_eq!(op_rep_import(0), [1, 0x11, 0, 3, 0, 0, 0, 0]);
        assert_eq!(op_rep_import(1), [1, 0x11, 0, 3, 0, 0, 0, 1]);
        let mut bus = [0u8; 32];
        bus[..3].copy_from_slice(b"1-2");
        assert_eq!(bus_id_of(&bus), "1-2");
        assert_eq!(
            attached_port("usbip: info: successfully attached to port 4"),
            4
        );
        assert_eq!(attached_port("port 12\r\n"), 12);
        assert_eq!(attached_port("no number"), 0);
        assert_eq!(attached_port("port x"), 0);
    }

    #[test]
    fn owner_of_connection() {
        let row = |local: u16, remote: u16, pid: u32| {
            [
                5,
                0x0100_007F,
                u32::from(local.to_be()),
                0x0100_007F,
                u32::from(remote.to_be()),
                pid,
            ]
        };
        let mut table = vec![2u32];
        table.extend(row(50000, 4000, 11));
        table.extend(row(50001, 4000, 22));
        assert_eq!(find_owner(&table, 50001, 4000), Some(22));
        assert_eq!(find_owner(&table, 50000, 4000), Some(11));
        assert_eq!(find_owner(&table, 50002, 4000), None);
        assert_eq!(find_owner(&[], 1, 2), None);
    }

    fn import(port: u16, bus: &str) -> (TcpStream, [u8; 8]) {
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let mut req = vec![1, 0x11, 0x80, 0x03, 0, 0, 0, 0];
        let mut b = [0u8; 32];
        b[..bus.len()].copy_from_slice(bus.as_bytes());
        req.extend(b);
        c.write_all(&req).unwrap();
        let mut reply = [0u8; 8];
        c.read_exact(&mut reply).unwrap();
        (c, reply)
    }

    // Loopback only: no usbip.exe, no device.
    #[test]
    fn handshake_on_loopback() {
        let server = UsbIpServer::new().unwrap();
        let port = server.port();
        // Not armed: refused.
        let (_c, reply) = import(port, "1-1");
        assert_eq!(reply, op_rep_import(1));
        // Armed for another process: refused, and stays armed.
        let _other = server.arm_for_test("1-2", vec![7; 312], 1);
        let (_c, reply) = import(port, "1-2");
        assert_eq!(reply, op_rep_import(1));
        assert!(server.shared.armed.lock().unwrap().contains_key("1-2"));
        // Armed for this process (as usbip.exe would be): accepted with the device info.
        let connected = server.arm_for_test("1-3", vec![7; 312], std::process::id());
        let (mut c, reply) = import(port, "1-3");
        assert_eq!(reply, op_rep_import(0));
        let mut info = vec![0u8; 312];
        c.read_exact(&mut info).unwrap();
        assert_eq!(info, vec![7; 312]);
        let mut accepted = connected.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!server.shared.armed.lock().unwrap().contains_key("1-3"));
        // The connection handed over is the client's.
        c.write_all(&[1, 2, 3]).unwrap();
        let mut got = [0u8; 3];
        accepted.read_exact(&mut got).unwrap();
        assert_eq!(got, [1, 2, 3]);
        // Another op is refused by closing.
        let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        c.write_all(&[1, 0x11, 0x80, 0x05, 0, 0, 0, 0]).unwrap();
        let mut any = [0u8; 1];
        assert_eq!(c.read(&mut any).unwrap_or(0), 0);
        drop(server);
    }

    #[test]
    #[ignore = "reads this machine's file system"]
    fn live_client_installed() {
        println!(
            "usbip-win2 client installed: {}",
            UsbIpServer::client_installed()
        );
    }
}
