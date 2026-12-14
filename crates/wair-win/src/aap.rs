//! Opening an AAP channel through the service, and the pipe as the session's transport.

use std::io;
use std::time::Duration;

use wair_core::session::Transport;
use wair_ipc::aap::{FromService, hello};
use wair_ipc::{AAP_PIPE, SERVICE_NAME, error};

use crate::pipe::Pipe;

/// How long the service may take to open the channel (it pages nobody: the link is already up).
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const ERROR_INVALID_DATA: i32 = 13;
const ERROR_BROKEN_PIPE: i32 = 109;

/// Opens an AAP channel to `address`, as `ServicePipes.OpenAap` does. The error carries the Win32
/// code: 1167 no ACL link, 170 open by another client, 1225 refused by the AirPods, 121 no answer
/// in 15 s, else a pipe error (2 when the service is not running).
pub fn open(address: u64) -> io::Result<Pipe> {
    let pipe = Pipe::connect(AAP_PIPE, SERVICE_NAME)?;
    pipe.write(&hello(address))?;
    let code = match pipe.read(Some(REPLY_TIMEOUT))? {
        None => error::TIMEOUT as i32,
        Some(m) if m.is_empty() => ERROR_BROKEN_PIPE,
        Some(m) => match FromService::decode(&m) {
            Ok(FromService::OpenResult(r)) => r as i32,
            _ => ERROR_INVALID_DATA,
        },
    };
    if code == error::SUCCESS as i32 { Ok(pipe) } else { Err(io::Error::from_raw_os_error(code)) }
}

impl Transport for Pipe {
    fn read(&self) -> io::Result<Vec<u8>> {
        Pipe::read(self, None)?.ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
    }

    fn write(&self, message: &[u8], timeout: Duration) -> io::Result<()> { self.write_within(message, Some(timeout)) }

    fn cancel(&self) { Pipe::cancel(self) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens a channel to the pair in `WAIR_AAP_ADDRESS` (hex) through the running service and closes
    /// it at once. Read-only: while the C# app holds the channel, the service answers 170.
    #[test]
    #[ignore = "needs WPodsService and WAIR_AAP_ADDRESS"]
    fn live_open_aap() {
        let address = std::env::var("WAIR_AAP_ADDRESS").ok().and_then(|a| wair_core::mac::parse(&a)).expect("WAIR_AAP_ADDRESS");
        match open(address) {
            Ok(pipe) => {
                println!("open: channel up");
                drop(pipe);
            }
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(-1) as u32;
                println!("open: {e} ({code})");
                assert!([error::BUSY, error::NOT_CONNECTED, error::REFUSED, error::TIMEOUT].contains(&code), "{e}");
            }
        }
    }
}
