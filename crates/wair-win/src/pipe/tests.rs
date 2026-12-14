use std::sync::Arc;
use std::thread;
use std::time::Instant;

use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_MESSAGE, PIPE_WAIT};

use super::*;

/// A message-mode pipe server in this process, standing in for the service.
struct Server(HANDLE);

// SAFETY: used from one thread at a time.
unsafe impl Send for Server {}

impl Drop for Server {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl Server {
    fn new(name: &str) -> Self {
        let path = wide(&format!(r"\\.\pipe\{name}"));
        let h = unsafe {
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                ptr::null(),
            )
        };
        assert_ne!(h, INVALID_HANDLE_VALUE, "{}", io::Error::last_os_error());
        Server(h)
    }

    fn accept(&self) {
        let ok = unsafe { ConnectNamedPipe(self.0, ptr::null_mut()) };
        assert!(ok != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED);
    }

    /// Waits for a client that may already have connected and gone (a refused one).
    fn accept_any(&self) { unsafe { ConnectNamedPipe(self.0, ptr::null_mut()) }; }

    fn send(&self, m: &[u8]) {
        let mut n = 0;
        assert_ne!(unsafe { WriteFile(self.0, m.as_ptr(), m.len() as u32, &mut n, ptr::null_mut()) }, 0);
        assert_eq!(n as usize, m.len());
    }

    fn recv(&self) -> Vec<u8> {
        let mut buf = vec![0u8; 4096];
        let mut n = 0;
        assert_ne!(unsafe { ReadFile(self.0, buf.as_mut_ptr(), buf.len() as u32, &mut n, ptr::null_mut()) }, 0);
        buf.truncate(n as usize);
        buf
    }
}

fn unique(tag: &str) -> String { format!("wair-win-test-{}-{tag}", std::process::id()) }

fn ours(pid: u32) -> bool { pid == std::process::id() }

#[test]
fn keeps_message_boundaries_both_ways() {
    let name = unique("messages");
    let server = Server::new(&name);
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    let expected = big.clone();
    let t = thread::spawn(move || {
        server.accept();
        server.send(&[0x20, 0x01]);
        server.send(&[0x22, 0x00, 0x03, b'1']);
        server.send(&big);
        assert_eq!(server.recv(), [0x26]);
        assert_eq!(server.recv(), [0x23, 0x01]);
        // Dropping the server closes the pipe.
    });
    let pipe = Pipe::connect_checked(&name, ours).unwrap();
    let wait = Some(Duration::from_secs(5));
    assert_eq!(pipe.read(wait).unwrap().unwrap(), [0x20, 0x01]);
    assert_eq!(pipe.read(wait).unwrap().unwrap(), [0x22, 0x00, 0x03, b'1']);
    assert_eq!(pipe.read(wait).unwrap().unwrap(), expected);
    pipe.write(&[0x26]).unwrap();
    pipe.write(&[0x23, 0x01]).unwrap();
    t.join().unwrap();
    let err = pipe.read(wait).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
}

#[test]
fn a_read_can_time_out_and_the_pipe_still_works() {
    let name = unique("timeout");
    let server = Server::new(&name);
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let t = thread::spawn(move || {
        server.accept();
        rx.recv().unwrap();
        server.send(b"late");
        rx.recv().ok();
    });
    let pipe = Pipe::connect_checked(&name, ours).unwrap();
    let start = Instant::now();
    assert_eq!(pipe.read(Some(Duration::from_millis(150))).unwrap(), None);
    assert!(start.elapsed() >= Duration::from_millis(140));
    tx.send(()).unwrap();
    assert_eq!(pipe.read(Some(Duration::from_secs(5))).unwrap().unwrap(), b"late");
    drop(tx);
    t.join().unwrap();
}

#[test]
fn cancel_ends_a_waiting_read() {
    let name = unique("cancel");
    let server = Server::new(&name);
    let t = thread::spawn(move || {
        server.accept();
        thread::sleep(Duration::from_millis(500));
    });
    let pipe = Arc::new(Pipe::connect_checked(&name, ours).unwrap());
    let reader = {
        let pipe = pipe.clone();
        thread::spawn(move || pipe.read(None))
    };
    thread::sleep(Duration::from_millis(100));
    pipe.cancel();
    let err = reader.join().unwrap().unwrap_err();
    assert_eq!(err.raw_os_error(), Some(ERROR_OPERATION_ABORTED as i32));
    // Later calls fail at once, even a read started after the cancel.
    let start = Instant::now();
    assert_eq!(pipe.read(None).unwrap_err().raw_os_error(), Some(ERROR_OPERATION_ABORTED as i32));
    assert_eq!(pipe.write(&[1]).unwrap_err().raw_os_error(), Some(ERROR_OPERATION_ABORTED as i32));
    assert!(start.elapsed() < Duration::from_millis(100));
    t.join().unwrap();
}

#[test]
fn a_cancel_from_another_thread_ends_a_read_started_after_it() {
    let name = unique("cancel-race");
    let server = Server::new(&name);
    let t = thread::spawn(move || {
        server.accept();
        thread::sleep(Duration::from_millis(300));
    });
    let pipe = Arc::new(Pipe::connect_checked(&name, ours).unwrap());
    for _ in 0..50 {
        let p = pipe.clone();
        let reader = thread::spawn(move || p.read(Some(Duration::from_secs(5))));
        pipe.cancel();
        assert!(reader.join().unwrap().is_err());
    }
    t.join().unwrap();
}

#[test]
fn refuses_a_server_that_is_not_the_service() {
    let name = unique("squatter");
    let server = Server::new(&name);
    let t = thread::spawn(move || server.accept_any());
    let err = Pipe::connect_checked(&name, |_| false).err().unwrap();
    assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    t.join().unwrap();
    // Our own process is not the WPods service either.
    let name = unique("not-service");
    let server = Server::new(&name);
    let t = thread::spawn(move || server.accept_any());
    let err = Pipe::connect(&name, wair_ipc::SERVICE_NAME).err().unwrap();
    assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
    t.join().unwrap();
}

#[test]
fn a_missing_pipe_is_not_found() {
    let err = Pipe::connect_checked(&unique("missing"), ours).err().unwrap();
    assert_eq!(err.raw_os_error(), Some(2));
}

/// Reads the installed C# service's status pipe without sending anything: it sends its state and
/// update information right after a connection, which must decode. Run with
/// `cargo test -p wair-win -- --ignored live` while WPodsService runs.
#[test]
#[ignore = "needs the installed WPods service"]
fn live_service_status_pipe() {
    use wair_ipc::status::FromService;

    assert!(service_process_id(wair_ipc::SERVICE_NAME).is_some(), "WPodsService is not running");
    let pipe = Pipe::connect(wair_ipc::STATUS_PIPE, wair_ipc::SERVICE_NAME).unwrap();
    let mut seen = Vec::new();
    while let Some(m) = pipe.read(Some(Duration::from_secs(3))).unwrap() {
        let decoded = FromService::decode(&m).unwrap_or_else(|e| panic!("{e:?} for {m:02X?}"));
        println!("{decoded:?}");
        seen.push(decoded);
        if seen.len() == 2 {
            break;
        }
    }
    assert!(seen.iter().any(|m| matches!(m, FromService::State { .. })), "{seen:?}");
    assert!(seen.iter().any(|m| matches!(m, FromService::UpdateInfo(_))), "{seen:?}");
}
