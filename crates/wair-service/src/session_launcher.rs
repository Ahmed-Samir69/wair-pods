//! Starts a program as the user signed in to a session (`SessionLauncher.cs`): the service runs
//! as LocalSystem in session 0, the app in the user's.

use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows_sys::Win32::System::Threading::{CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW};

/// The desktop the app opens on.
const DESKTOP: &str = r"winsta0\default";

/// The command line: the program's quoted path alone.
pub fn command_line(exe: &Path) -> Vec<u16> {
    let mut cmd: Vec<u16> = vec![u16::from(b'"')];
    cmd.extend(exe.as_os_str().encode_wide());
    cmd.push(u16::from(b'"'));
    cmd.push(0);
    cmd
}

/// Starts `exe` in `session` as its signed-in user, with that user's environment, in the
/// program's folder. Failures are logged, never returned.
pub fn start(session: u32, exe: &Path) {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: plain query; the token is closed below.
    if unsafe { WTSQueryUserToken(session, &mut token) } == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        log::warn!(target: "update", "no signed-in user in session {session} (Win32 error {e}); app not reopened");
        return;
    }
    let mut env: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: the token is open; a failure leaves `env` null (then the service's environment is used).
    unsafe { CreateEnvironmentBlock(&mut env, token, 0) };
    let mut desktop: Vec<u16> = DESKTOP.encode_utf16().chain(Some(0)).collect();
    let mut cmd = command_line(exe);
    let dir: Option<Vec<u16>> = exe.parent().map(|d| d.as_os_str().encode_wide().chain(Some(0)).collect());
    // SAFETY: zero is a valid STARTUPINFOW / PROCESS_INFORMATION.
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_mut_ptr();
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
    // SAFETY: every pointer is valid for the call; the command line is writable as required.
    let ok = unsafe {
        CreateProcessAsUserW(
            token,
            ptr::null(),
            cmd.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            env,
            dir.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        // SAFETY: reads this thread's last error.
        let e = unsafe { GetLastError() };
        log::warn!(target: "update", "app not reopened in session {session}: Win32 error {e}");
    } else {
        // SAFETY: both handles were returned open.
        unsafe {
            CloseHandle(pi.hProcess);
            CloseHandle(pi.hThread);
        }
        log::info!(target: "update", "app reopened in session {session}");
    }
    // SAFETY: the block came from CreateEnvironmentBlock; the token is owned.
    unsafe {
        if !env.is_null() {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_is_the_quoted_path() {
        let cmd = command_line(Path::new(r"C:\Program Files\wair-pods\wair-pods.exe"));
        assert_eq!(String::from_utf16(&cmd[..cmd.len() - 1]).unwrap(), r#""C:\Program Files\wair-pods\wair-pods.exe""#);
        assert_eq!(cmd.last(), Some(&0));
    }
}
