//! The client end of the service's pipes, as the C# `ServicePipes.Connect` opens them: message mode,
//! only the access the pipe's ACL grants users, identification-only impersonation, and a check
//! that the server process is the service (so another process that took the name first is refused).
//!
//! I/O is overlapped, so one thread can wait in [`Pipe::read`] while another writes, and
//! [`Pipe::cancel`] ends a waiting read or write and fails every later one.

use std::io;
use std::mem::{size_of, zeroed};
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeServerProcessId, PIPE_READMODE_MESSAGE, SetNamedPipeHandleState, WaitNamedPipeW,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
    SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject};

use crate::wide;

/// Read and write data and attributes plus SYNCHRONIZE: exactly what the pipe's ACL grants
/// interactive users. GENERIC_WRITE would also ask for FILE_APPEND_DATA (creating pipe
/// instances) and be refused.
const PIPE_ACCESS: u32 = 0x0010_0183;
/// How long to wait for a free instance when every one is busy.
const BUSY_WAIT_MS: u32 = 2000;
/// The first read's buffer; a longer message is read in further pieces.
const READ_CHUNK: usize = 64 * 1024 + 64;

/// One connection to a pipe of the service.
pub struct Pipe {
    handle: HANDLE,
    /// Set once by [`Pipe::cancel`]; every call waits on it next to its own event.
    cancelled: Event,
}

// SAFETY: a pipe handle can be used from any thread; reads and writes each use their own OVERLAPPED.
unsafe impl Send for Pipe {}
unsafe impl Sync for Pipe {}

impl Drop for Pipe {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and still open.
        unsafe { CloseHandle(self.handle) };
    }
}

/// A manual-reset event for one overlapped call.
struct Event(HANDLE);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: plain creation; the handle is closed on drop.
        let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(h)) }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseHandle(self.0) };
    }
}

enum Io {
    Done(usize),
    /// A message longer than the buffer: this many bytes were read, the rest waits.
    More(usize),
    TimedOut,
}

/// The process ID of a running Windows service, `None` when it is not running or cannot be queried.
pub fn service_process_id(service: &str) -> Option<u32> {
    let name = wide(service);
    // SAFETY: handles are checked and closed; the status buffer has the size given.
    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return None;
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let pid = if svc.is_null() {
            None
        } else {
            let mut status: SERVICE_STATUS_PROCESS = zeroed();
            let mut needed = 0;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            );
            CloseServiceHandle(svc);
            (ok != 0 && status.dwProcessId != 0).then_some(status.dwProcessId)
        };
        CloseServiceHandle(scm);
        pid
    }
}

/// Opens the service's virtual mic pipe (`WPods.Mic`).
pub fn connect_mic() -> io::Result<Pipe> { Pipe::connect(wair_ipc::MIC_PIPE, wair_ipc::SERVICE_NAME) }

/// Tells the service to run Hands-Free itself for the pair (HD voice on) or not, over a
/// connection of its own to `WPods.Service` (`ServiceStatus.SetHdVoice`); the service keeps the
/// choice until it restarts, and the connection manager repeats it on every attach.
pub fn send_hd_voice(address: u64, on: bool) -> io::Result<()> {
    let pipe = Pipe::connect(wair_ipc::STATUS_PIPE, wair_ipc::SERVICE_NAME)?;
    pipe.write_within(&wair_ipc::status::ToService::SetHdVoice { address, on }.encode(), Some(Duration::from_secs(2)))
}

impl Pipe {
    /// Opens `\\.\pipe\<name>` if the service `service` runs its server. Errors carry the Win32
    /// code: 2 no such pipe (the service is not running), 231 every instance busy after 2 s,
    /// 5 the pipe is not the service's or is not open to this user.
    pub fn connect(name: &str, service: &str) -> io::Result<Self> {
        Self::connect_checked(name, |pid| service_process_id(service) == Some(pid))
    }

    /// Opens `\\.\pipe\<name>` if `server_ok` accepts the server's process ID.
    pub fn connect_checked(name: &str, server_ok: impl FnOnce(u32) -> bool) -> io::Result<Self> {
        let path = wide(&format!(r"\\.\pipe\{name}"));
        let open = || {
            // SAFETY: path is NUL-terminated; the handle is owned by the returned Pipe.
            let h = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    PIPE_ACCESS,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(h) }
        };
        let cancelled = Event::new()?;
        let handle = match open() {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                // SAFETY: path is NUL-terminated.
                if unsafe { WaitNamedPipeW(path.as_ptr(), BUSY_WAIT_MS) } == 0 {
                    return Err(e);
                }
                open()?
            }
            other => other?,
        };
        let pipe = Pipe { handle, cancelled };
        let mut server = 0;
        // SAFETY: the handle is open.
        if unsafe { GetNamedPipeServerProcessId(pipe.handle, &mut server) } == 0 || !server_ok(server) {
            return Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED as i32));
        }
        let mode = PIPE_READMODE_MESSAGE;
        // SAFETY: the handle is open; mode outlives the call.
        if unsafe { SetNamedPipeHandleState(pipe.handle, &mode, ptr::null(), ptr::null()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pipe)
    }

    /// Runs one overlapped call and waits for it, up to `timeout` (`None` = no limit).
    fn io(&self, timeout: Option<Duration>, start: impl FnOnce(&mut OVERLAPPED) -> i32) -> io::Result<Io> {
        // SAFETY: the event is open. A call after a cancel does not start.
        if unsafe { WaitForSingleObject(self.cancelled.0, 0) } == WAIT_OBJECT_0 {
            return Err(io::Error::from_raw_os_error(ERROR_OPERATION_ABORTED as i32));
        }
        let event = Event::new()?;
        // SAFETY: zero is a valid OVERLAPPED.
        let mut ov: OVERLAPPED = unsafe { zeroed() };
        ov.hEvent = event.0;
        if start(&mut ov) == 0 {
            // SAFETY: reads this thread's last error.
            let e = unsafe { GetLastError() };
            if e != ERROR_IO_PENDING && e != ERROR_MORE_DATA {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
        }
        let ms = timeout.map_or(INFINITE, |t| u32::try_from(t.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1));
        let events = [event.0, self.cancelled.0];
        // SAFETY: both events are open. A call that finished wins over a cancel (lowest index first).
        // On a timeout or a cancel the call is cancelled and then waited for, so the buffer and
        // OVERLAPPED stay valid until the system is done with them.
        let wait = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, ms) };
        let timed_out = wait == WAIT_TIMEOUT;
        if wait != WAIT_OBJECT_0 {
            unsafe { CancelIoEx(self.handle, &ov) };
        }
        let mut n = 0u32;
        // SAFETY: waits for the call started above to finish.
        if unsafe { GetOverlappedResult(self.handle, &ov, &mut n, 1) } != 0 {
            return Ok(Io::Done(n as usize));
        }
        // SAFETY: reads this thread's last error.
        match unsafe { GetLastError() } {
            ERROR_MORE_DATA => Ok(Io::More(n as usize)),
            ERROR_OPERATION_ABORTED if timed_out => Ok(Io::TimedOut),
            e => Err(io::Error::from_raw_os_error(e as i32)),
        }
    }

    /// The next whole message; `Ok(None)` when `timeout` passes first. When the service closes the
    /// pipe the error is `BrokenPipe` (109); after [`Pipe::cancel`] it is 995.
    pub fn read(&self, timeout: Option<Duration>) -> io::Result<Option<Vec<u8>>> {
        let mut message = Vec::new();
        let mut chunk = vec![0u8; READ_CHUNK];
        loop {
            // Only the wait for a message's start is limited; its other pieces are already there.
            let limit = if message.is_empty() { timeout } else { None };
            // SAFETY: the buffer outlives the call (io waits for it to finish).
            let r = self.io(limit, |ov| unsafe {
                ReadFile(self.handle, chunk.as_mut_ptr(), chunk.len() as u32, ptr::null_mut(), ov)
            })?;
            match r {
                Io::TimedOut => return Ok(None),
                Io::More(n) => message.extend_from_slice(&chunk[..n]),
                Io::Done(n) => {
                    message.extend_from_slice(&chunk[..n]);
                    return Ok(Some(message));
                }
            }
        }
    }

    /// Writes one message.
    pub fn write(&self, message: &[u8]) -> io::Result<()> { self.write_within(message, None) }

    /// Writes one message, giving up (`TimedOut`) after `timeout`.
    pub fn write_within(&self, message: &[u8], timeout: Option<Duration>) -> io::Result<()> {
        let len = u32::try_from(message.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: the message outlives the call (io waits for it to finish).
        match self.io(timeout, |ov| unsafe { WriteFile(self.handle, message.as_ptr(), len, ptr::null_mut(), ov) })? {
            Io::Done(n) if n == message.len() => Ok(()),
            Io::TimedOut => Err(io::Error::from(io::ErrorKind::TimedOut)),
            _ => Err(io::Error::from(io::ErrorKind::WriteZero)),
        }
    }

    /// Cancels every read and write on this pipe, now and later, from any thread (error 995).
    pub fn cancel(&self) {
        // SAFETY: both handles are open.
        unsafe { SetEvent(self.cancelled.0) };
    }
}

#[cfg(test)]
mod tests;
