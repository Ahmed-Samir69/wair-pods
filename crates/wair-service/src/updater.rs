//! The updater (`Updater.cs`): checks the latest GitHub release, downloads Setup only when its
//! SHA-256 matches GitHub's digest, and installs it silently as SYSTEM at the next service or app
//! start, or at once on "Update now".
//!
//! HTTP through WinHTTP, SHA-256 through BCrypt; the release JSON is read by a small parser here.
//! The C# verifies the download only against GitHub's digest (no Authenticode check), and so does
//! this port.

// The engine (`engine.rs`, ported separately) makes the updater and calls its statics; until then
// only the status pipe's fallback (`auto`, `current`) and the tests use this module.
#![allow(dead_code)]

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

pub use wair_ipc::status::UpdateStatus;
use wair_ipc::status::UpdateInfo;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME_HTTPS, WINHTTP_QUERY_ETAG,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen,
    WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use windows_sys::Win32::Storage::FileSystem::{CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_SHARE_READ};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForSingleObject,
};

use crate::log_file::program_data;
use crate::session_launcher;
use crate::setup::STATE_KEY;

const LATEST_RELEASE: &str = "https://api.github.com/repos/Yurcek/wair-pods/releases/latest";
const ASSET_NAME: &str = "wair-pods-Setup.exe";
/// "version|file|sha256"
const STAGED_VALUE: &str = "UpdateStaged";
/// "version|count"
const ATTEMPTS_VALUE: &str = "UpdateAttempts";
/// Session ids where the app ran, "1,2".
const RELAUNCH_VALUE: &str = "RelaunchSessions";
const AUTO_VALUE: &str = "AutoUpdate";
const MAX_ATTEMPTS: u32 = 3;
const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60 * 60);
/// A failed check (e.g. no network yet at Windows start) is retried after this.
const RETRY_DELAY: Duration = Duration::from_secs(5 * 60);
/// `HttpClient.Timeout`.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const ACCEPT: &str = "application/vnd.github+json";
/// The app's process name.
const APP_EXE: &str = "WPods.exe";

/// `%ProgramData%\WPods\updates`.
fn folder() -> PathBuf { program_data().join("WPods").join("updates") }

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

fn wide_path(p: &Path) -> Vec<u16> { p.as_os_str().encode_wide().chain(Some(0)).collect() }

fn win32(code: u32) -> io::Error { io::Error::from_raw_os_error(code as i32) }

// Version

/// `System.Version`: 2 to 4 components, -1 for a missing build or revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: i32,
    pub minor: i32,
    pub build: i32,
    pub revision: i32,
}

impl Version {
    pub const fn new(major: i32, minor: i32, build: i32) -> Self { Self { major, minor, build, revision: -1 } }

    /// `Version.TryParse`: each component an invariant integer, surrounding white space and a
    /// sign allowed, not negative.
    pub fn parse(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.split('.').collect();
        if !(2..=4).contains(&parts.len()) {
            return None;
        }
        let mut c = [-1i32; 4];
        for (i, p) in parts.iter().enumerate() {
            let p = p.trim_matches(|ch: char| ch == ' ' || ('\t'..='\r').contains(&ch));
            let digits = p.strip_prefix('+').or_else(|| p.strip_prefix('-').filter(|d| d.bytes().all(|b| b == b'0'))).unwrap_or(p);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            c[i] = digits.parse().ok()?;
        }
        Some(Self { major: c[0], minor: c[1], build: c[2], revision: c[3] })
    }

    /// Major.Minor.Build, a missing build as 0 (`Updater.Trim`).
    pub fn trim(self) -> Self { Self::new(self.major, self.minor, self.build.max(0)) }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)?;
        if self.build >= 0 {
            write!(f, ".{}", self.build)?;
            if self.revision >= 0 {
                write!(f, ".{}", self.revision)?;
            }
        }
        Ok(())
    }
}

/// The installed version (the package version, trimmed).
pub fn current() -> Version { Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(0, 0, 0)).trim() }

// Errors

/// Why a check or download failed; shown as "kind: message" in the log.
#[derive(Debug)]
pub enum Error {
    Http(String),
    Io(io::Error),
    Json(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(m) => write!(f, "http: {m}"),
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Json(m) => write!(f, "json: {m}"),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self { Self::Io(e) }
}

// Registry: HKLM\SOFTWARE\WPods\Service

fn reg_string(name: &str) -> Option<String> {
    let (key, value) = (wide(STATE_KEY), wide(name));
    let mut size = 0u32;
    // SAFETY: strings are NUL-terminated; the first call only asks the size.
    if unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, ptr::null_mut(), ptr::null_mut(), &mut size) } != 0 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: the buffer holds `size` bytes.
    if unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn reg_dword(name: &str) -> Option<u32> {
    let (key, value) = (wide(STATE_KEY), wide(name));
    let mut v = 0u32;
    let mut size = 4u32;
    // SAFETY: strings are NUL-terminated; the value is 4 bytes.
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, ptr::null_mut(), (&raw mut v).cast(), &mut size) };
    (r == 0).then_some(v)
}

/// Creates the key when missing (`CreateSubKey` + `SetValue`).
fn reg_set_string(name: &str, data: &str) -> io::Result<()> {
    let (key, value, data) = (wide(STATE_KEY), wide(name), wide(data));
    // SAFETY: strings are NUL-terminated; the data size includes the NUL.
    let r = unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
    if r == 0 { Ok(()) } else { Err(win32(r)) }
}

fn reg_set_dword(name: &str, data: u32) -> io::Result<()> {
    let (key, value) = (wide(STATE_KEY), wide(name));
    // SAFETY: strings are NUL-terminated; the data is 4 bytes.
    let r = unsafe { RegSetKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), REG_DWORD, (&raw const data).cast(), 4) };
    if r == 0 { Ok(()) } else { Err(win32(r)) }
}

/// A missing value is fine (`DeleteValue(name, throwOnMissingValue: false)`).
fn reg_delete_value(name: &str) {
    let (key, value) = (wide(STATE_KEY), wide(name));
    // SAFETY: strings are NUL-terminated.
    unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr()) };
}

/// Auto-install new versions (Setup's checkbox, then the app's switch); on when not set.
pub fn auto() -> bool { reg_dword(AUTO_VALUE) != Some(0) }

fn set_auto_value(on: bool) {
    if let Err(e) = reg_set_dword(AUTO_VALUE, u32::from(on)) {
        log::warn!(target: "update", "auto-update not saved: {e}");
    }
}

// Staged update

/// A downloaded and verified Setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    pub version: Version,
    pub file: PathBuf,
    /// Uppercase hex.
    pub sha256: String,
}

/// "version|file|sha256", the file not checked.
fn parse_staged(value: &str) -> Option<Staged> {
    let parts: Vec<&str> = value.split('|').collect();
    let [v, file, sha] = parts[..] else { return None };
    Some(Staged { version: Version::parse(v)?, file: PathBuf::from(file), sha256: sha.to_owned() })
}

/// The staged update whose file exists.
fn staged() -> Option<Staged> { reg_string(STAGED_VALUE).and_then(|v| parse_staged(&v)).filter(|s| s.file.is_file()) }

fn staged_newer() -> bool { staged().is_some_and(|s| s.version > current()) }

/// "version|count": the install attempts of `version`.
fn parse_attempts(value: &str, version: Version) -> u32 {
    let parts: Vec<&str> = value.split('|').collect();
    match parts[..] {
        [v, n] if v == version.to_string() => n.trim().parse::<i32>().map_or(0, |n| n.max(0) as u32),
        _ => 0,
    }
}

fn attempts_for(version: Option<Version>) -> u32 {
    match (version, reg_string(ATTEMPTS_VALUE)) {
        (Some(v), Some(value)) => parse_attempts(&value, v),
        _ => 0,
    }
}

fn clear_staged() {
    reg_delete_value(STAGED_VALUE);
    reg_delete_value(ATTEMPTS_VALUE);
    // Nothing is staged now: every Setup file goes.
    remove_leftovers();
}

// Release metadata

/// What a release check needs from `releases/latest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub tag: String,
    /// The tag as a trimmed version ("vR.Major.Minor"); `None` when it is not one.
    pub version: Option<Version>,
    pub asset_url: Option<String>,
    /// "sha256:<hex>", as GitHub reports it for release assets.
    pub digest: Option<String>,
    pub notes_url: Option<String>,
}

impl Release {
    /// The release when it is newer than `installed` and has Setup.
    pub fn available(&self, installed: Version) -> Option<Version> { self.version.filter(|&v| v > installed && self.asset_url.is_some()) }
}

/// Reads `tag_name`, the `wair-pods-Setup.exe` asset's URL and digest, and `html_url`; a
/// missing `tag_name`, `assets` or asset `name` is an error, as in the C#.
pub fn parse_release(text: &str) -> Result<Release, Error> {
    let root = json::parse(text).map_err(Error::Json)?;
    let tag = root.property("tag_name")?.string()?.unwrap_or_default();
    let version = Version::parse(tag.trim_start_matches('v')).map(Version::trim);
    let mut asset_url = None;
    let mut digest = None;
    for asset in root.property("assets")?.array()? {
        if asset.property("name")?.string()?.as_deref() == Some(ASSET_NAME) {
            asset_url = asset.property("browser_download_url")?.string()?;
            digest = match asset.try_property("digest")? {
                Some(d) => d.string()?,
                None => None,
            };
        }
    }
    let notes_url = match root.try_property("html_url")? {
        Some(h) => h.string()?,
        None => None,
    };
    Ok(Release { tag, version, asset_url, digest, notes_url })
}

/// The expected SHA-256 (uppercase hex) when the asset may be downloaded: HTTPS only, and no
/// digest, no install.
pub fn verified_source(url: Option<&str>, digest: Option<&str>) -> Option<String> {
    let url = url?;
    let digest = digest?;
    let https = url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    let sha = digest.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("sha256:"));
    (https && sha).then(|| digest[7..].to_uppercase())
}

/// Setup's command line after the file name.
pub fn setup_args(log: &Path) -> Vec<String> {
    let mut args: Vec<String> = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/FROMSERVICE=1"].map(String::from).into();
    args.push(format!("/LOG={}", log.display()));
    args
}

/// "1,2" to session ids; empty and invalid entries are skipped.
fn parse_sessions(value: &str) -> Vec<u32> { value.split(',').filter(|s| !s.is_empty()).filter_map(|s| s.trim().parse().ok()).collect() }

// SHA-256 (BCrypt)

struct Hash(BCRYPT_HASH_HANDLE);

impl Drop for Hash {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { BCryptDestroyHash(self.0) };
    }
}

fn nt(status: i32) -> io::Result<()> {
    if status < 0 { Err(io::Error::other(format!("BCrypt error 0x{status:08X}"))) } else { Ok(()) }
}

/// The SHA-256 of everything `reader` yields.
pub fn sha256(mut reader: impl Read) -> io::Result<[u8; 32]> {
    let mut h = Hash(ptr::null_mut());
    // SAFETY: the pseudo-handle needs no provider; BCrypt allocates the hash object.
    nt(unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut h.0, ptr::null_mut(), 0, ptr::null(), 0, 0) })?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        // SAFETY: `n` bytes of the buffer are valid.
        nt(unsafe { BCryptHashData(h.0, buf.as_ptr(), n as u32, 0) })?;
    }
    let mut out = [0u8; 32];
    // SAFETY: SHA-256 output is 32 bytes.
    nt(unsafe { BCryptFinishHash(h.0, out.as_mut_ptr(), 32, 0) })?;
    Ok(out)
}

/// Uppercase hex (`Convert.ToHexString`).
pub fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02X}")).collect() }

/// The uppercase hex SHA-256 of an open file, from its start.
fn hash_open(file: &mut File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    Ok(hex(&sha256(&mut *file)?))
}

pub fn hash_file(path: &Path) -> io::Result<String> { hash_open(&mut File::open(path)?) }

// WinHTTP

struct Internet(*mut core::ffi::c_void);

impl Drop for Internet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle is owned.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn last_http_error(what: &str) -> Error { Error::Http(format!("{what}: {}", io::Error::last_os_error())) }

/// One GET's response.
struct Response {
    request: Internet,
    _connect: Internet,
    _session: Internet,
    status: u32,
}

impl Response {
    fn header(&self, query: u32) -> Option<String> {
        let mut size = 0u32;
        // SAFETY: the first call only asks the size.
        let ok = unsafe { WinHttpQueryHeaders(self.request.0, query, ptr::null(), ptr::null_mut(), &mut size, ptr::null_mut()) };
        // SAFETY: reads this thread's last error.
        if ok != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: the buffer holds `size` bytes.
        if unsafe { WinHttpQueryHeaders(self.request.0, query, ptr::null(), buf.as_mut_ptr().cast(), &mut size, ptr::null_mut()) } == 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    fn ensure_success(&self) -> Result<(), Error> {
        if (200..300).contains(&self.status) {
            Ok(())
        } else {
            Err(Error::Http(format!("response status code does not indicate success: {}", self.status)))
        }
    }

    fn copy_to(&self, out: &mut impl Write) -> Result<(), Error> {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0u32;
            // SAFETY: the buffer holds its length.
            if unsafe { WinHttpReadData(self.request.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n) } == 0 {
                return Err(last_http_error("read"));
            }
            if n == 0 {
                return Ok(());
            }
            out.write_all(&buf[..n as usize])?;
        }
    }
}

/// GETs `url` with the updater's headers (`User-Agent: wair-pods/<version>`, `Accept:
/// application/vnd.github+json`) plus `extra` header lines; redirects are followed (not from
/// HTTPS to HTTP), the system proxy used.
fn get(url: &str, extra: &str) -> Result<Response, Error> {
    let agent = wide(&format!("wair-pods/{}", current()));
    // SAFETY: plain calls on handles owned by the guards; strings are NUL-terminated.
    unsafe {
        let session = Internet(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, ptr::null(), ptr::null(), 0));
        if session.0.is_null() {
            return Err(last_http_error("open"));
        }
        let ms = HTTP_TIMEOUT.as_millis() as i32;
        WinHttpSetTimeouts(session.0, ms, ms, ms, ms);
        let url_w: Vec<u16> = url.encode_utf16().collect();
        let mut parts = URL_COMPONENTS {
            dwStructSize: size_of::<URL_COMPONENTS>() as u32,
            dwSchemeLength: u32::MAX,
            dwHostNameLength: u32::MAX,
            dwUrlPathLength: u32::MAX,
            dwExtraInfoLength: u32::MAX,
            ..URL_COMPONENTS::default()
        };
        if WinHttpCrackUrl(url_w.as_ptr(), url_w.len() as u32, 0, &mut parts) == 0 {
            return Err(last_http_error("url"));
        }
        let slice = |p: *mut u16, n: u32| if p.is_null() { &[][..] } else { std::slice::from_raw_parts(p, n as usize) };
        let host: Vec<u16> = slice(parts.lpszHostName, parts.dwHostNameLength).iter().copied().chain(Some(0)).collect();
        let path: Vec<u16> = slice(parts.lpszUrlPath, parts.dwUrlPathLength)
            .iter()
            .chain(slice(parts.lpszExtraInfo, parts.dwExtraInfoLength))
            .copied()
            .chain(Some(0))
            .collect();
        let connect = Internet(WinHttpConnect(session.0, host.as_ptr(), parts.nPort, 0));
        if connect.0.is_null() {
            return Err(last_http_error("connect"));
        }
        let flags = if parts.nScheme == WINHTTP_INTERNET_SCHEME_HTTPS { WINHTTP_FLAG_SECURE } else { 0 };
        let verb = wide("GET");
        let request = Internet(WinHttpOpenRequest(connect.0, verb.as_ptr(), path.as_ptr(), ptr::null(), ptr::null(), ptr::null(), flags));
        if request.0.is_null() {
            return Err(last_http_error("request"));
        }
        let headers = wide(&format!("Accept: {ACCEPT}\r\n{extra}"));
        if WinHttpSendRequest(request.0, headers.as_ptr(), u32::MAX, ptr::null(), 0, 0, 0) == 0 {
            return Err(last_http_error("send"));
        }
        if WinHttpReceiveResponse(request.0, ptr::null_mut()) == 0 {
            return Err(last_http_error("receive"));
        }
        let mut status = 0u32;
        let mut size = 4u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            ptr::null(),
            (&raw mut status).cast(),
            &mut size,
            ptr::null_mut(),
        ) == 0
        {
            return Err(last_http_error("status"));
        }
        Ok(Response { request, _connect: connect, _session: session, status })
    }
}

// Processes

/// Running processes: (id, executable name).
fn processes() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    // SAFETY: the snapshot handle is closed below; the entry has its size set.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut e);
        while ok != 0 {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            out.push((e.th32ProcessID, String::from_utf16_lossy(&e.szExeFile[..len])));
            ok = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    out
}

/// The app's processes (`Process.GetProcessesByName("WPods")`).
fn app_processes() -> Vec<u32> {
    processes().into_iter().filter(|(_, name)| name.eq_ignore_ascii_case(APP_EXE)).map(|(pid, _)| pid).collect()
}

/// The sessions the app runs in: the new service reopens it there.
fn record_app_sessions() {
    let mut sessions: Vec<u32> = Vec::new();
    for pid in app_processes() {
        let mut session = 0;
        // SAFETY: plain query.
        if unsafe { ProcessIdToSessionId(pid, &mut session) } != 0 && !sessions.contains(&session) {
            sessions.push(session);
        }
    }
    let value = sessions.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    if let Err(e) = reg_set_string(RELAUNCH_VALUE, &value) {
        log::warn!(target: "update", "app sessions not recorded: {e}");
    }
}

/// The app closes when it sees the Installing state; waits up to 10 s for that.
fn wait_for_apps_to_close() {
    for _ in 0..100 {
        if app_processes().is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    log::warn!(target: "update", "the app did not close within 10 s; Setup closes it");
}

/// The full image path of a process and a handle to wait on it; `None` when protected or gone.
fn process_image(pid: u32) -> Option<(HANDLE, String)> {
    // SAFETY: the handle is returned to the caller, who closes it.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) == 0 {
            CloseHandle(h);
            return None;
        }
        Some((h, String::from_utf16_lossy(&buf[..len as usize])))
    }
}

/// The Setup that installed this version may still be finishing: its file goes once every Setup
/// there has exited.
fn remove_after_setup() {
    let prefix = format!("{}\\", folder().display()).to_lowercase();
    for (pid, _) in processes() {
        if let Some((h, path)) = process_image(pid) {
            if path.to_lowercase().starts_with(&prefix) {
                // SAFETY: the handle is open with SYNCHRONIZE.
                unsafe { WaitForSingleObject(h, INFINITE) };
            }
            // SAFETY: opened by process_image.
            unsafe { CloseHandle(h) };
        }
    }
    remove_leftovers();
}

// Folders

fn is_link(path: &Path) -> bool { fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0) }

/// A security descriptor from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn new(sddl: &str) -> io::Result<Self> {
        let s = wide(sddl);
        let mut sd = ptr::null_mut();
        // SAFETY: the string is NUL-terminated; freed on drop.
        if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(s.as_ptr(), SDDL_REVISION_1, &mut sd, ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(sd))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

/// `%ProgramData%\WPods`: SYSTEM and Administrators full control, users read and execute,
/// inherited by everything in it, ProgramData's own rules not inherited.
pub const DATA_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
/// `%ProgramData%\WPods\updates`: SYSTEM and Administrators only.
pub const UPDATE_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Limits `%ProgramData%\WPods` to SYSTEM and Administrators (users read only), without
/// ProgramData's inheritance, which lets any user plant a link that would redirect this service's
/// deletes. A link in its place is left alone.
pub fn protect_data_folder() {
    let Some(root) = folder().parent().map(Path::to_path_buf) else { return };
    let result = (|| -> io::Result<()> {
        fs::create_dir_all(&root)?;
        if is_link(&root) {
            log::warn!(target: "update", "{} is a link: not protected", root.display());
            return Ok(());
        }
        let sd = Descriptor::new(DATA_FOLDER_SDDL)?;
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = ptr::null_mut();
        // SAFETY: the descriptor is valid; the DACL points into it.
        if unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut dacl, &mut defaulted) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let path = wide_path(&root);
        // SAFETY: the path is NUL-terminated; the DACL outlives the call.
        let r = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null(),
            )
        };
        if r == 0 { Ok(()) } else { Err(win32(r)) }
    })();
    if let Err(e) = result {
        log::warn!(target: "update", "{} not protected: {e}", root.display());
    }
}

/// The update folder and its parent are real folders, not links: only then are files in it deleted.
fn folder_is_own() -> bool {
    let dir = folder();
    for d in [dir.parent().unwrap_or(&dir), dir.as_path()] {
        if d.is_dir() && is_link(d) {
            log::warn!(target: "update", "{} is a link: update files not touched", d.display());
            return false;
        }
    }
    true
}

/// Whether `path` is owned by SYSTEM or Administrators.
fn owned_by_system_or_admins(path: &Path) -> io::Result<bool> {
    let p = wide_path(path);
    let mut owner: PSID = ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the path is NUL-terminated; `owner` points into `sd`, freed below.
    let r = unsafe {
        GetNamedSecurityInfoW(p.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), &mut sd)
    };
    if r != 0 {
        return Err(win32(r));
    }
    let mut ours = false;
    for alias in ["SY", "BA"] {
        let s = wide(alias);
        let mut sid: PSID = ptr::null_mut();
        // SAFETY: the string is NUL-terminated; the SID is freed below.
        if unsafe { ConvertStringSidToSidW(s.as_ptr(), &mut sid) } != 0 {
            // SAFETY: both SIDs are valid.
            ours |= unsafe { EqualSid(owner, sid) } != 0;
            // SAFETY: allocated by ConvertStringSidToSidW.
            unsafe { LocalFree(sid) };
        }
    }
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(sd) };
    Ok(ours)
}

/// `%ProgramData%\WPods\updates` readable and writable only by SYSTEM and Administrators (other
/// users could otherwise create files there). A folder someone else made first is replaced; a link
/// there is removed (only the link).
fn prepare_folder() -> io::Result<()> {
    let dir = folder();
    let root = dir.parent().unwrap_or(&dir);
    fs::create_dir_all(root)?;
    if is_link(root) {
        return Err(io::Error::other(format!("{} is a link", root.display())));
    }
    if is_link(&dir) {
        log::warn!(target: "update", "{} was a link; removed", dir.display());
        fs::remove_dir(&dir)?;
    }
    if dir.is_dir() {
        if owned_by_system_or_admins(&dir)? {
            return Ok(());
        }
        fs::remove_dir_all(&dir)?;
    }
    let sd = Descriptor::new(UPDATE_FOLDER_SDDL)?;
    let sa = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd.0, bInheritHandle: 0 };
    let p = wide_path(&dir);
    // SAFETY: the path is NUL-terminated; the descriptor outlives the call.
    if unsafe { CreateDirectoryW(p.as_ptr(), &sa) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
            return Err(e);
        }
    }
    Ok(())
}

/// Deletes Setup files other than the staged one; a running one stays until it has exited.
fn remove_leftovers() {
    if !folder_is_own() {
        return;
    }
    let keep = staged().map(|s| s.file.to_string_lossy().to_lowercase());
    let Ok(entries) = fs::read_dir(folder()) else { return };
    for f in entries.flatten().map(|e| e.path()) {
        let is_exe = f.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")) && f.is_file();
        if !is_exe || keep.as_deref() == Some(f.to_string_lossy().to_lowercase().as_str()) {
            continue;
        }
        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        match fs::remove_file(&f) {
            Ok(()) => log::info!(target: "update", "removed {name}"),
            Err(e) => log::info!(target: "update", "{name} not removed yet: {e}"),
        }
    }
}

// Setup

/// Starts the staged Setup. The file stays open with read-only sharing from the hash check until
/// Setup runs, so it cannot be swapped. `failed` runs on a thread of its own when Setup ends with
/// this service still running.
fn launch(staged: &Staged, app_running: bool, failed: Box<dyn FnOnce() + Send>) -> bool {
    let result = (|| -> io::Result<bool> {
        let mut hold = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&staged.file)?;
        if hash_open(&mut hold)? != staged.sha256 {
            log::warn!(target: "update", "staged {} changed on disk; removed", staged.version);
            drop(hold);
            clear_staged();
            return Ok(false);
        }
        if app_running {
            wait_for_apps_to_close();
        }
        let attempts = attempts_for(Some(staged.version)) + 1;
        reg_set_string(ATTEMPTS_VALUE, &format!("{}|{attempts}", staged.version))?;
        let log = staged.file.parent().unwrap_or(Path::new("")).join(format!("setup-{}.log", staged.version));
        let mut setup = Command::new(&staged.file).args(setup_args(&log)).creation_flags(CREATE_NO_WINDOW).spawn()?;
        log::info!(target: "update", "Setup {} started (attempt {attempts}), log {}", staged.version, log.display());
        let version = staged.version;
        thread::spawn(move || {
            let code = setup.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            log::warn!(target: "update", "Setup {version} ended (exit code {code}) without replacing this service");
            failed();
        });
        drop(hold);
        Ok(true)
    })();
    result.unwrap_or_else(|e| {
        log::error!(target: "update", "Setup {} could not start: {e}", staged.version);
        false
    })
}

/// Installs a newer staged update at service start; true means the adapter must not be taken over
/// meanwhile. `failed` runs on a thread of its own when Setup ends without replacing this service.
pub fn install_staged_at_start(failed: impl FnOnce() + Send + 'static) -> bool {
    let Some(staged) = staged() else { return false };
    if staged.version <= current() {
        log::info!(target: "update", "{} is installed; removing the staged copy", staged.version);
        clear_staged();
        thread::spawn(remove_after_setup);
        return false;
    }
    if attempts_for(Some(staged.version)) >= MAX_ATTEMPTS {
        log::warn!(target: "update", "{} failed to install {MAX_ATTEMPTS} times; not trying again until a newer release", staged.version);
        return false;
    }
    // The app may already run (e.g. a service restart): it closes on "updating" and is reopened afterwards.
    record_app_sessions();
    launch(
        &staged,
        false,
        Box::new(move || {
            relaunch_app();
            failed();
        }),
    )
}

/// Reopens the app in the sessions it ran in before it closed for Setup.
pub fn relaunch_app() {
    let sessions = reg_string(RELAUNCH_VALUE);
    reg_delete_value(RELAUNCH_VALUE);
    let exe = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(APP_EXE))).unwrap_or_else(|| PathBuf::from(APP_EXE));
    for session in parse_sessions(sessions.as_deref().unwrap_or("")) {
        session_launcher::start(session, &exe);
    }
}

// Timer

/// `System.Threading.Timer`: calls back at `due`, then every `period`, until dropped.
struct Timer {
    state: Mutex<(Option<Instant>, Duration, bool)>,
    changed: Condvar,
}

impl Timer {
    fn start(due: Duration, period: Duration, tick: impl Fn() -> bool + Send + 'static) -> Arc<Self> {
        let timer = Arc::new(Self { state: Mutex::new((Some(Instant::now() + due), period, false)), changed: Condvar::new() });
        let weak: Weak<Self> = Arc::downgrade(&timer);
        let _ = thread::Builder::new().name("update timer".into()).spawn(move || {
            loop {
                let Some(t) = weak.upgrade() else { return };
                let mut s = lock(&t.state);
                if s.2 {
                    return;
                }
                let now = Instant::now();
                match s.0 {
                    Some(at) if at <= now => {
                        s.0 = Some(now + s.1);
                        drop(s);
                        drop(t);
                        if !tick() {
                            return;
                        }
                    }
                    Some(at) => drop(t.changed.wait_timeout(s, at - now).unwrap_or_else(PoisonError::into_inner)),
                    None => drop(t.changed.wait(s).unwrap_or_else(PoisonError::into_inner)),
                }
            }
        });
        timer
    }

    fn change(&self, due: Duration, period: Duration) {
        let mut s = lock(&self.state);
        s.0 = Some(Instant::now() + due);
        s.1 = period;
        self.changed.notify_all();
    }

    fn dispose(&self) {
        lock(&self.state).2 = true;
        self.changed.notify_all();
    }
}

// Updater

/// The update state for the app; `error` is "" or D1 (download failed), D2 (download refused or
/// not matching its digest), D3 (Setup failed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateState {
    pub status: UpdateStatus,
    pub auto: bool,
    pub checked: bool,
    pub available: Option<Version>,
    pub notes_url: Option<String>,
    pub error: String,
}

impl UpdateState {
    /// The status pipe's message body.
    pub fn info(&self) -> UpdateInfo {
        UpdateInfo {
            status: self.status,
            auto: self.auto,
            checked: self.checked,
            installed: current().to_string(),
            available: self.available.map(|v| v.to_string()).unwrap_or_default(),
            notes_url: self.notes_url.clone().unwrap_or_default(),
            error: self.error.clone(),
        }
    }
}

struct Fields {
    etag: Option<String>,
    available: Option<Version>,
    asset_url: Option<String>,
    digest: Option<String>,
    notes_url: Option<String>,
    checked: bool,
    error: String,
    status: UpdateStatus,
    working: bool,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            etag: None,
            available: None,
            asset_url: None,
            digest: None,
            notes_url: None,
            checked: false,
            error: String::new(),
            status: UpdateStatus::Idle,
            working: false,
        }
    }
}

struct Inner {
    changed: Box<dyn Fn() + Send + Sync>,
    fields: Mutex<Fields>,
    now: AtomicBool,
    timer: Mutex<Option<Arc<Timer>>>,
}

/// Checks every 5 hours (first at once), downloads when auto-update is on, installs on "Update
/// now" or at the next app or service start. `changed` runs on every state change.
pub struct Updater {
    inner: Arc<Inner>,
}

impl Updater {
    pub fn new(changed: impl Fn() + Send + Sync + 'static) -> Self {
        let mut fields = Fields::default();
        if let Some(s) = staged().filter(|s| s.version > current()) {
            fields.available = Some(s.version);
            fields.status = UpdateStatus::Ready;
        }
        if attempts_for(fields.available) >= MAX_ATTEMPTS {
            fields.error = "D3".into();
        }
        let inner = Arc::new(Inner { changed: Box::new(changed), fields: Mutex::new(fields), now: AtomicBool::new(false), timer: Mutex::new(None) });
        let weak = Arc::downgrade(&inner);
        let timer = Timer::start(Duration::ZERO, CHECK_INTERVAL, move || match weak.upgrade() {
            Some(inner) => {
                thread::spawn(move || inner.run());
                true
            }
            None => false,
        });
        *lock(&inner.timer) = Some(timer);
        Self { inner }
    }

    pub fn state(&self) -> UpdateState { self.inner.state() }

    pub fn set_auto(&self, on: bool) {
        set_auto_value(on);
        log::info!(target: "update", "auto-update {}", if on { "on" } else { "off" });
        (self.inner.changed)();
        if on {
            self.check_now();
        }
    }

    pub fn check_now(&self) { self.inner.spawn_run(); }

    /// "Update now": downloads if needed and installs at once (Bluetooth pauses for a few seconds).
    pub fn update_now(&self) {
        self.inner.now.store(true, Ordering::SeqCst);
        self.inner.spawn_run();
    }

    /// Installs a downloaded update when the app starts; the app closes for Setup and is reopened.
    pub fn app_started(&self) {
        if let Some(s) = staged().filter(|s| s.version > current() && attempts_for(Some(s.version)) < MAX_ATTEMPTS) {
            log::info!(target: "update", "the app started with {} downloaded: installing it now", s.version);
            self.update_now();
        }
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        if let Some(t) = lock(&self.inner.timer).take() {
            t.dispose();
        }
    }
}

impl crate::pipes::UpdateControl for Updater {
    fn info(&self) -> UpdateInfo { self.state().info() }

    fn set_auto(&self, on: bool) { Updater::set_auto(self, on) }

    fn check_now(&self) { Updater::check_now(self) }

    fn update_now(&self) { Updater::update_now(self) }
}

impl Inner {
    fn state(&self) -> UpdateState {
        let f = lock(&self.fields);
        UpdateState {
            status: f.status,
            auto: auto(),
            checked: f.checked,
            available: f.available,
            notes_url: f.notes_url.clone(),
            error: f.error.clone(),
        }
    }

    fn spawn_run(self: &Arc<Self>) {
        let me = Arc::clone(self);
        thread::spawn(move || me.run());
    }

    fn set_status(&self, status: UpdateStatus) {
        lock(&self.fields).status = status;
        (self.changed)();
    }

    fn set_error(&self, code: &str) {
        lock(&self.fields).error = code.to_owned();
        (self.changed)();
    }

    fn retry_later(&self) {
        if let Some(t) = lock(&self.timer).as_ref() {
            t.change(RETRY_DELAY, CHECK_INTERVAL);
        }
    }

    /// One run at a time: check, download when auto-update is on or on "Update now", install at
    /// once only for the latter.
    fn run(self: &Arc<Self>) {
        {
            let mut f = lock(&self.fields);
            if f.working {
                return;
            }
            f.working = true;
        }
        if let Err(e) = self.run_steps() {
            log::warn!(target: "update", "failed: {e}; next try in {} minutes", RETRY_DELAY.as_secs() / 60);
            if self.state().status == UpdateStatus::Downloading {
                self.set_error("D1");
            }
            self.retry_later();
        }
        {
            let mut f = lock(&self.fields);
            f.working = false;
            self.now.store(false, Ordering::SeqCst);
            if f.status != UpdateStatus::Installing {
                f.status = if staged_newer() { UpdateStatus::Ready } else { UpdateStatus::Idle };
            }
        }
        (self.changed)();
    }

    fn run_steps(self: &Arc<Self>) -> Result<(), Error> {
        remove_leftovers();
        self.set_status(UpdateStatus::Checking);
        if let Err(e) = self.check() {
            match staged() {
                // "Update now" without a working check (e.g. offline): the verified update already downloaded installs.
                Some(offline) if self.now.load(Ordering::SeqCst) && offline.version > current() => {
                    log::warn!(target: "update", "check failed ({e}); installing the downloaded {}", offline.version);
                    lock(&self.fields).available = Some(offline.version);
                }
                _ => return Err(e),
            }
        }
        let now = self.now.load(Ordering::SeqCst);
        let Some(version) = lock(&self.fields).available else { return Ok(()) };
        if !now && !auto() {
            return Ok(());
        }
        let mut found = staged();
        if found.as_ref().is_none_or(|s| s.version != version) {
            self.set_status(UpdateStatus::Downloading);
            found = self.download(version)?;
        }
        let Some(staged) = found else { return Ok(()) };
        if !self.now.load(Ordering::SeqCst) {
            log::info!(target: "update", "{version} ready; installs the next time wair-pods starts");
            return Ok(());
        }
        // Where the app runs is recorded before it hears "installing" (it closes at once).
        record_app_sessions();
        self.set_status(UpdateStatus::Installing);
        let me = Arc::clone(self);
        if !launch(&staged, true, Box::new(move || me.setup_failed())) {
            self.setup_failed();
        }
        Ok(())
    }

    /// "Update now" did not install: the staged update stays for the next try, and the app that
    /// closed is reopened.
    fn setup_failed(&self) {
        log::warn!(target: "update", "the update was not installed");
        {
            let mut f = lock(&self.fields);
            f.status = if staged_newer() { UpdateStatus::Ready } else { UpdateStatus::Idle };
            f.error = "D3".into();
        }
        (self.changed)();
        relaunch_app();
    }

    fn check(&self) -> Result<(), Error> {
        let etag = lock(&self.fields).etag.clone();
        let extra = etag.map(|e| format!("If-None-Match: {e}\r\n")).unwrap_or_default();
        let response = get(LATEST_RELEASE, &extra)?;
        if response.status == 304 || response.status == 404 {
            // Same answer as last time, or the project has no release yet.
            lock(&self.fields).checked = true;
            return Ok(());
        }
        response.ensure_success()?;
        let mut body = Vec::new();
        response.copy_to(&mut body)?;
        let release = parse_release(&String::from_utf8_lossy(&body))?;
        let Some(version) = release.version else {
            log::warn!(target: "update", "check: tag \"{}\" is not a version", release.tag);
            return Ok(());
        };
        if let Some(s) = staged().filter(|s| s.version > version) {
            // The release it came from was withdrawn: it must not install.
            log::info!(target: "update", "staged {} is newer than the latest release {version}; removed", s.version);
            clear_staged();
        }
        let installed = current();
        {
            let mut f = lock(&self.fields);
            f.checked = true;
            f.etag = response.header(WINHTTP_QUERY_ETAG);
            f.available = release.available(installed);
            f.asset_url = release.asset_url.clone();
            f.digest = release.digest.clone();
            f.notes_url = release.notes_url.clone();
            if f.available.is_none() {
                f.error.clear();
            }
        }
        let asset = if release.asset_url.is_some() { "found" } else { "missing" };
        log::info!(target: "update", "check: latest {version}, installed {installed}, asset {asset}");
        Ok(())
    }

    /// Downloads and verifies the Setup of `version`; `None` (and the error set) when refused or
    /// not matching its digest.
    fn download(&self, version: Version) -> Result<Option<Staged>, Error> {
        let (url, digest) = {
            let f = lock(&self.fields);
            (f.asset_url.clone(), f.digest.clone())
        };
        let (Some(url), Some(expected)) = (url.clone(), verified_source(url.as_deref(), digest.as_deref())) else {
            log::warn!(
                target: "update",
                "download refused: url {}, digest {}",
                url.as_deref().unwrap_or("missing"),
                digest.as_deref().unwrap_or("missing")
            );
            self.set_error("D2");
            return Ok(None);
        };
        prepare_folder()?;
        let file = folder().join(format!("wair-pods-Setup-{version}.exe"));
        {
            let response = get(&url, "")?;
            response.ensure_success()?;
            let mut target = OpenOptions::new().write(true).create(true).truncate(true).share_mode(0).open(&file)?;
            response.copy_to(&mut target)?;
        }
        if hash_file(&file)? != expected {
            log::warn!(target: "update", "download of {version} does not match its digest");
            fs::remove_file(&file)?;
            self.set_error("D2");
            return Ok(None);
        }
        reg_set_string(STAGED_VALUE, &format!("{version}|{}|{expected}", file.display()))?;
        log::info!(target: "update", "downloaded {version}, digest verified");
        self.set_error("");
        Ok(Some(Staged { version, file, sha256: expected }))
    }
}

/// A small JSON reader for the release metadata (`System.Text.Json`'s `GetProperty`,
/// `TryGetProperty`, `GetString`, `EnumerateArray`).
mod json {
    use super::Error;

    #[derive(Clone, Debug, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Number(f64),
        String(String),
        Array(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        fn kind(&self) -> &'static str {
            match self {
                Self::Null => "null",
                Self::Bool(_) => "boolean",
                Self::Number(_) => "number",
                Self::String(_) => "string",
                Self::Array(_) => "array",
                Self::Object(_) => "object",
            }
        }

        /// The property; an error when missing or when this is not an object.
        pub fn property(&self, name: &str) -> Result<&Value, Error> {
            self.try_property(name)?.ok_or_else(|| Error::Json(format!("property \"{name}\" missing")))
        }

        pub fn try_property(&self, name: &str) -> Result<Option<&Value>, Error> {
            match self {
                Self::Object(members) => Ok(members.iter().find(|(k, _)| k == name).map(|(_, v)| v)),
                other => Err(Error::Json(format!("expected an object, found {}", other.kind()))),
            }
        }

        /// A string, `None` for null, an error otherwise.
        pub fn string(&self) -> Result<Option<String>, Error> {
            match self {
                Self::String(s) => Ok(Some(s.clone())),
                Self::Null => Ok(None),
                other => Err(Error::Json(format!("expected a string, found {}", other.kind()))),
            }
        }

        pub fn array(&self) -> Result<&[Value], Error> {
            match self {
                Self::Array(items) => Ok(items),
                other => Err(Error::Json(format!("expected an array, found {}", other.kind()))),
            }
        }
    }

    pub fn parse(text: &str) -> Result<Value, String> {
        let mut p = Parser { b: text.as_bytes(), i: 0, depth: 0 };
        let v = p.value()?;
        p.ws();
        if p.i != p.b.len() {
            return Err(format!("unexpected data at {}", p.i));
        }
        Ok(v)
    }

    struct Parser<'a> {
        b: &'a [u8],
        i: usize,
        depth: u32,
    }

    impl Parser<'_> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            }
        }

        fn err<T>(&self, what: &str) -> Result<T, String> { Err(format!("{what} at {}", self.i)) }

        fn eat(&mut self, c: u8) -> Result<(), String> {
            self.ws();
            if self.b.get(self.i) == Some(&c) {
                self.i += 1;
                Ok(())
            } else {
                self.err(&format!("expected '{}'", c as char))
            }
        }

        fn literal(&mut self, word: &str, v: Value) -> Result<Value, String> {
            if self.b[self.i..].starts_with(word.as_bytes()) {
                self.i += word.len();
                Ok(v)
            } else {
                self.err("invalid literal")
            }
        }

        fn value(&mut self) -> Result<Value, String> {
            self.ws();
            self.depth += 1;
            if self.depth > 64 {
                return self.err("too deep");
            }
            let v = match self.b.get(self.i) {
                Some(b'{') => {
                    self.i += 1;
                    let mut members = Vec::new();
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                    } else {
                        loop {
                            self.ws();
                            let k = self.string()?;
                            self.eat(b':')?;
                            let v = self.value()?;
                            members.push((k, v));
                            self.ws();
                            match self.b.get(self.i) {
                                Some(b',') => self.i += 1,
                                Some(b'}') => {
                                    self.i += 1;
                                    break;
                                }
                                _ => return self.err("expected ',' or '}'"),
                            }
                        }
                    }
                    Value::Object(members)
                }
                Some(b'[') => {
                    self.i += 1;
                    let mut items = Vec::new();
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                    } else {
                        loop {
                            items.push(self.value()?);
                            self.ws();
                            match self.b.get(self.i) {
                                Some(b',') => self.i += 1,
                                Some(b']') => {
                                    self.i += 1;
                                    break;
                                }
                                _ => return self.err("expected ',' or ']'"),
                            }
                        }
                    }
                    Value::Array(items)
                }
                Some(b'"') => Value::String(self.string()?),
                Some(b't') => self.literal("true", Value::Bool(true))?,
                Some(b'f') => self.literal("false", Value::Bool(false))?,
                Some(b'n') => self.literal("null", Value::Null)?,
                Some(b'-' | b'0'..=b'9') => {
                    let start = self.i;
                    while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.i += 1;
                    }
                    let s = std::str::from_utf8(&self.b[start..self.i]).map_err(|e| e.to_string())?;
                    Value::Number(s.parse().map_err(|_| format!("invalid number at {start}"))?)
                }
                _ => return self.err("unexpected character"),
            };
            self.depth -= 1;
            Ok(v)
        }

        fn hex4(&mut self) -> Result<u32, String> {
            let s = self.b.get(self.i..self.i + 4).ok_or("truncated escape")?;
            let s = std::str::from_utf8(s).map_err(|e| e.to_string())?;
            let v = u32::from_str_radix(s, 16).map_err(|_| format!("invalid escape at {}", self.i))?;
            self.i += 4;
            Ok(v)
        }

        fn string(&mut self) -> Result<String, String> {
            if self.b.get(self.i) != Some(&b'"') {
                return self.err("expected a string");
            }
            self.i += 1;
            let mut out = Vec::new();
            loop {
                let Some(&c) = self.b.get(self.i) else { return self.err("unterminated string") };
                self.i += 1;
                match c {
                    b'"' => break,
                    b'\\' => {
                        let Some(&e) = self.b.get(self.i) else { return self.err("unterminated string") };
                        self.i += 1;
                        let ch = match e {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'u' => {
                                let hi = self.hex4()?;
                                let code = if (0xD800..0xDC00).contains(&hi) && self.b[self.i..].starts_with(b"\\u") {
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    0x10000 + ((hi - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF)
                                } else {
                                    hi
                                };
                                char::from_u32(code).unwrap_or('\u{FFFD}')
                            }
                            _ => return self.err("invalid escape"),
                        };
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    c if c < 0x20 => return self.err("control character in string"),
                    c => out.push(c),
                }
            }
            String::from_utf8(out).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `releases/latest` as GitHub's REST API answers it (shortened), with what `Updater.cs` reads.
    const LATEST: &str = r#"{
  "url": "https://api.github.com/repos/Yurcek/wair-pods/releases/1",
  "html_url": "https://github.com/Yurcek/wair-pods/releases/tag/v0.5.1",
  "id": 1,
  "tag_name": "v0.5.1",
  "name": "wair-pods 0.5.1 \u2014 \"quiet\"",
  "draft": false,
  "prerelease": false,
  "author": { "login": "x", "site_admin": false },
  "assets": [
    {
      "name": "wair-pods-Setup.exe.sig",
      "browser_download_url": "https://github.com/Yurcek/wair-pods/releases/download/v0.5.1/wair-pods-Setup.exe.sig",
      "digest": "sha256:00"
    },
    {
      "name": "wair-pods-Setup.exe",
      "size": 123456,
      "content_type": "application/x-msdownload",
      "digest": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
      "browser_download_url": "https://github.com/Yurcek/wair-pods/releases/download/v0.5.1/wair-pods-Setup.exe",
      "uploader": null
    }
  ],
  "body": "line 1\r\nline 2 \ud83c\udfa7"
}"#;

    #[test]
    fn versions_parse_print_and_compare_like_system_version() {
        let v = Version::parse("0.5.1").unwrap();
        assert_eq!(v, Version::new(0, 5, 1));
        assert_eq!(v.to_string(), "0.5.1");
        assert_eq!(Version::parse("1.2").unwrap().to_string(), "1.2");
        assert_eq!(Version::parse("1.2").unwrap().trim().to_string(), "1.2.0");
        assert_eq!(Version::parse("1.2.3.4").unwrap().to_string(), "1.2.3.4");
        assert_eq!(Version::parse("1.2.3.4").unwrap().trim(), Version::new(1, 2, 3));
        assert_eq!(Version::parse(" 1 . +2 ").unwrap(), Version { major: 1, minor: 2, build: -1, revision: -1 });
        for bad in ["", "1", "1.", "a.b", "1.-2", "1.2.3.4.5", "1.2b", "99999999999.0", "v1.2"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
        assert!(Version::parse("0.5.1").unwrap() > Version::parse("0.5.0").unwrap());
        assert!(Version::parse("0.10.0").unwrap() > Version::parse("0.9.9").unwrap());
        assert!(Version::parse("1.2.3.0").unwrap() > Version::parse("1.2.3").unwrap());
        assert!(Version::parse("1.2").unwrap() < Version::parse("1.2.0").unwrap());
        assert_eq!(Version::parse("1.2").unwrap().trim(), Version::parse("1.2.0").unwrap());
    }

    #[test]
    fn current_is_the_package_version() {
        assert_eq!(current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn release_metadata_is_read_as_updater_cs_reads_it() {
        let r = parse_release(LATEST).unwrap();
        assert_eq!(r.tag, "v0.5.1");
        assert_eq!(r.version, Some(Version::new(0, 5, 1)));
        assert_eq!(r.asset_url.as_deref(), Some("https://github.com/Yurcek/wair-pods/releases/download/v0.5.1/wair-pods-Setup.exe"));
        assert_eq!(r.digest.as_deref(), Some("sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
        assert_eq!(r.notes_url.as_deref(), Some("https://github.com/Yurcek/wair-pods/releases/tag/v0.5.1"));
        assert_eq!(r.available(Version::new(0, 5, 0)), Some(Version::new(0, 5, 1)));
        assert_eq!(r.available(Version::new(0, 5, 1)), None);
        assert_eq!(r.available(Version::new(0, 6, 0)), None);
    }

    #[test]
    fn release_edge_cases() {
        // A "vR.Major" tag is trimmed to three parts.
        let r = parse_release(r#"{"tag_name":"v1.2","assets":[]}"#).unwrap();
        assert_eq!(r.version, Some(Version::new(1, 2, 0)));
        assert_eq!((&r.asset_url, &r.digest, &r.notes_url), (&None, &None, &None));
        assert_eq!(r.available(Version::new(0, 1, 0)), None, "no Setup asset, nothing available");
        // Not a version: reported, not an error.
        let r = parse_release(r#"{"tag_name":"nightly","assets":[]}"#).unwrap();
        assert_eq!(r.version, None);
        // A null tag reads as "".
        assert_eq!(parse_release(r#"{"tag_name":null,"assets":[]}"#).unwrap().tag, "");
        // An asset without a digest.
        let r = parse_release(r#"{"tag_name":"v2.0.0","assets":[{"name":"wair-pods-Setup.exe","browser_download_url":"https://x/y"}]}"#).unwrap();
        assert_eq!((r.asset_url.as_deref(), r.digest), (Some("https://x/y"), None));
        // What System.Text.Json would throw on.
        for bad in [
            r#"{"assets":[]}"#,
            r#"{"tag_name":"v1.0.0"}"#,
            r#"{"tag_name":1,"assets":[]}"#,
            r#"{"tag_name":"v1.0.0","assets":{}}"#,
            r#"{"tag_name":"v1.0.0","assets":[{"size":1}]}"#,
            r#"{"tag_name":"v1.0.0","assets":[]"#,
            r#"[]"#,
            "",
        ] {
            assert!(parse_release(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn json_strings_and_numbers() {
        let v = json::parse(r#"{"a":"x\"\\\/\n\u00e9\ud83c\udfa7","b":[1,-2.5e3,true,false,null],"c":{}}"#).unwrap();
        assert_eq!(v.property("a").unwrap().string().unwrap().as_deref(), Some("x\"\\/\n\u{e9}\u{1F3A7}"));
        assert_eq!(v.property("b").unwrap().array().unwrap().len(), 5);
        assert_eq!(v.property("b").unwrap().array().unwrap()[1], json::Value::Number(-2500.0));
        assert!(v.property("c").unwrap().try_property("x").unwrap().is_none());
    }

    #[test]
    fn downloads_need_https_and_a_sha256_digest() {
        let url = Some("https://github.com/x/wair-pods-Setup.exe");
        assert_eq!(verified_source(url, Some("sha256:abcdef0123")), Some("ABCDEF0123".to_owned()));
        assert_eq!(verified_source(Some("HTTPS://x"), Some("SHA256:ab")), Some("AB".to_owned()));
        assert_eq!(verified_source(Some("http://x"), Some("sha256:ab")), None);
        assert_eq!(verified_source(None, Some("sha256:ab")), None);
        assert_eq!(verified_source(url, None), None);
        assert_eq!(verified_source(url, Some("sha512:ab")), None);
        assert_eq!(verified_source(Some("https:/"), Some("sha256")), None);
    }

    #[test]
    fn sha256_through_bcrypt() {
        assert_eq!(hex(&sha256(&b"abc"[..]).unwrap()), "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD");
        assert_eq!(hex(&sha256(&b""[..]).unwrap()), "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855");
        // Longer than one read.
        let big = vec![b'a'; 1_000_000];
        assert_eq!(hex(&sha256(&big[..]).unwrap()), "CDC76E5C9914FB9281A1C7E284D73E67F1809A48A497200E046D39CCC7112CD0");
    }

    #[test]
    fn a_downloaded_file_matches_its_digest_only_unchanged() {
        let dir = std::env::temp_dir().join(format!("wair-service-updater-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("wair-pods-Setup-0.5.1.exe");
        fs::write(&file, b"abc").unwrap();
        let r = parse_release(LATEST).unwrap();
        let expected = verified_source(r.asset_url.as_deref(), r.digest.as_deref()).unwrap();
        assert_eq!(hash_file(&file).unwrap(), expected);
        let mut held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&file).unwrap();
        assert_eq!(hash_open(&mut held).unwrap(), expected);
        assert_eq!(hash_open(&mut held).unwrap(), expected, "hashes from the start again");
        drop(held);
        fs::write(&file, b"abd").unwrap();
        assert_ne!(hash_file(&file).unwrap(), expected);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_values_parse() {
        let s = parse_staged(r"0.5.1|C:\ProgramData\WPods\updates\wair-pods-Setup-0.5.1.exe|ABCD").unwrap();
        assert_eq!(s.version, Version::new(0, 5, 1));
        assert_eq!(s.file, PathBuf::from(r"C:\ProgramData\WPods\updates\wair-pods-Setup-0.5.1.exe"));
        assert_eq!(s.sha256, "ABCD");
        assert_eq!(parse_staged("0.5.1|x"), None);
        assert_eq!(parse_staged("0.5.1|x|y|z"), None);
        assert_eq!(parse_staged("nope|x|y"), None);

        let v = Version::new(0, 5, 1);
        assert_eq!(parse_attempts("0.5.1|2", v), 2);
        assert_eq!(parse_attempts("0.5.0|2", v), 0);
        assert_eq!(parse_attempts("0.5.1|x", v), 0);
        assert_eq!(parse_attempts("0.5.1", v), 0);

        assert_eq!(parse_sessions("1,2"), [1, 2]);
        assert_eq!(parse_sessions(""), Vec::<u32>::new());
        assert_eq!(parse_sessions("3,,x,4"), [3, 4]);
    }

    #[test]
    fn setup_runs_silently_with_a_log() {
        let log = Path::new(r"C:\ProgramData\WPods\updates\setup-0.5.1.log");
        assert_eq!(
            setup_args(log),
            ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/FROMSERVICE=1", r"/LOG=C:\ProgramData\WPods\updates\setup-0.5.1.log"]
        );
    }

    #[test]
    fn state_becomes_the_pipe_message() {
        let s = UpdateState {
            status: UpdateStatus::Ready,
            auto: false,
            checked: true,
            available: Some(Version::new(0, 5, 1)),
            notes_url: None,
            error: "D3".into(),
        };
        let info = s.info();
        assert_eq!((info.status, info.auto, info.checked), (UpdateStatus::Ready, false, true));
        assert_eq!((info.installed, info.available.as_str(), info.notes_url.as_str(), info.error.as_str()), (current().to_string(), "0.5.1", "", "D3"));
    }

    #[test]
    fn folders_and_acls() {
        assert!(folder().ends_with(r"WPods\updates"));
        for sddl in [DATA_FOLDER_SDDL, UPDATE_FOLDER_SDDL] {
            Descriptor::new(sddl).unwrap();
        }
    }

    #[test]
    fn timer_fires_then_follows_changes() {
        let (tx, rx) = std::sync::mpsc::channel();
        let timer = Timer::start(Duration::ZERO, Duration::from_secs(3600), move || tx.send(Instant::now()).is_ok());
        rx.recv_timeout(Duration::from_secs(2)).expect("first tick at once");
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "no second tick before the period");
        let start = Instant::now();
        timer.change(Duration::from_millis(50), Duration::from_secs(3600));
        let at = rx.recv_timeout(Duration::from_secs(2)).expect("tick after change");
        assert!(at >= start + Duration::from_millis(45));
        timer.dispose();
    }
}
