use std::ptr;
use std::sync::mpsc;
use std::time::Instant;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_DUPLEX, ReadFile, WriteFile};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_WAIT};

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
        let path = crate::wide(&format!(r"\\.\pipe\{name}"));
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

    fn send(&self, m: &FromService) {
        let m = m.encode();
        let mut n = 0;
        assert_ne!(unsafe { WriteFile(self.0, m.as_ptr(), m.len() as u32, &mut n, ptr::null_mut()) }, 0);
    }

    fn recv(&self) -> ToService {
        let mut buf = vec![0u8; 4096];
        let mut n = 0;
        assert_ne!(unsafe { ReadFile(self.0, buf.as_mut_ptr(), buf.len() as u32, &mut n, ptr::null_mut()) }, 0);
        ToService::decode(&buf[..n as usize]).unwrap()
    }
}

fn next(rx: &mpsc::Receiver<Change>) -> Change { rx.recv_timeout(Duration::from_secs(10)).expect("a change") }

#[test]
fn announces_once_replays_hd_voice_and_reconnects() {
    let name = format!("wair-win-test-{}-status", std::process::id());
    let server = Server::new(&name);
    let (tx, rx) = mpsc::channel();
    let pipe_name = name.clone();
    let client = ServiceStatus::start_with(
        Box::new(move || Pipe::connect_checked(&pipe_name, |pid| pid == std::process::id())),
        Box::new(move |c| tx.send(c).unwrap()),
    );
    client.set_hd_voice(0x1122_3344_5566, true);
    let mut update = unknown_update();
    update.available = "2.1.0".into();

    server.accept();
    // Sent before the connect or after it, the HD voice choice arrives once, after "app started".
    assert_eq!(server.recv(), ToService::AppStarted);
    assert_eq!(server.recv(), ToService::SetHdVoice { address: 0x1122_3344_5566, on: true });
    server.send(&FromService::State { state: ServiceState::Running, detail: String::new() });
    server.send(&FromService::UpdateInfo(update.clone()));
    assert_eq!(next(&rx), Change::State { state: State::Running, detail: String::new() });
    assert_eq!(next(&rx), Change::Update(update.clone()));
    // The same update again is no change.
    server.send(&FromService::UpdateInfo(update.clone()));
    // An advert the service heard passes on as it came.
    let advert = Advert { address: 0x40DA_5C66_8CB3, kind: 1, rssi: -61, data: vec![0x07, 0x19, 0x01, 0x14, 0x20] };
    server.send(&FromService::Advert(advert.clone()));
    assert_eq!(next(&rx), Change::Advert(advert));
    client.retry();
    assert_eq!(server.recv(), ToService::Retry);
    assert_eq!(client.state(), (Some(State::Running), String::new()));
    assert_eq!(client.update(), update);

    // The service restarts: the client reopens the pipe after 1 s and says only HD voice again.
    let start = Instant::now();
    drop(server);
    let server = Server::new(&name);
    server.accept();
    assert!(start.elapsed() >= Duration::from_millis(900), "{:?}", start.elapsed());
    assert_eq!(server.recv(), ToService::SetHdVoice { address: 0x1122_3344_5566, on: true });
    server.send(&FromService::State { state: ServiceState::Unsupported, detail: "not-usb".into() });
    assert_eq!(next(&rx), Change::State { state: State::Unsupported, detail: "not-usb".into() });

    client.stop();
    client.update_now();
    drop(server);
    assert!(rx.recv_timeout(Duration::from_millis(1500)).is_err(), "no change after stop");
}
