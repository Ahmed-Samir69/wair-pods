//! The command line (`Program.cs`): the Windows service when run without arguments, otherwise a
//! command for Setup or the SCM's recovery (see [`USAGE`]). Also the service host, the setup
//! commands (`ServiceSetup`: `sc.exe` exactly as the C# runs it) and the `log` crate logger that
//! writes the service log (`log_file.rs`).
//!
//! The engine (`Engine.cs`), the radio driver (`RadioDriver.cs`) and the USB/IP server
//! (`UsbIp.cs`) are ported separately: they plug in through [`EngineHooks`] and
//! [`ServiceEngine`]; until then [`Unported`] stands in.

use std::ffi::c_void;
use std::io;
use std::os::windows::process::CommandExt;
use std::process::{Command as Process, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use log::{Level, LevelFilter, Log, Metadata, Record};
use windows_sys::Win32::Foundation::{ERROR_CALL_NOT_IMPLEMENTED, ERROR_FILE_NOT_FOUND, ERROR_SERVICE_DOES_NOT_EXIST, NO_ERROR};
use windows_sys::Win32::Media::timeBeginPeriod;
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RegDeleteTreeW};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW, SC_HANDLE,
    SC_MANAGER_CONNECT, SERVICE_ACCEPT_POWEREVENT, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_POWEREVENT, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::log_file::{self, LogFile};

/// The Windows service's name (`ServiceSetup.Name`).
pub const NAME: &str = wair_ipc::SERVICE_NAME;
const DISPLAY_NAME: &str = "wair-pods Bluetooth Service";
const DESCRIPTION: &str = "Runs the Bluetooth adapter for wair-pods: the AirPods control channel and the wair-pods microphone.";
/// The service's state under HKLM (`RadioDriver.StateKey`).
pub const STATE_KEY: &str = r"SOFTWARE\WPods\Service";
pub const USAGE: &str = "usage: WPods.Service.exe [--install | --stop | --uninstall | --restore-native | --replug | --guard | --status]";
/// How long `--install` waits for the service to run, and `--stop` for it to stop.
const START_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(60);
/// `ServiceController.WaitForStatus` polls this often.
const POLL: Duration = Duration::from_millis(250);
/// What the stop handler asks the SCM for (`RequestAdditionalTime(30000)`).
const STOP_WAIT_HINT_MS: u32 = 30_000;
/// `System.ServiceProcess.TimeoutException`'s message.
const TIMEOUT_TEXT: &str = "Time out has expired and the operation has not been completed.";

fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(PoisonError::into_inner) }

// The engine's side

/// What the command line needs from the engine, the radio driver and the USB/IP server. The
/// flags are the engine's values under [`STATE_KEY`].
pub trait EngineHooks: Sync {
    /// `Engine.RestoreNative`: gives the adapter back to Windows' own driver; false when it could not.
    fn restore_native(&self) -> bool;
    /// `Engine.GuardTripped`: the Guard gave the adapter back after repeated failures.
    fn guard_tripped(&self) -> bool;
    fn set_guard_tripped(&self, on: bool);
    /// `Engine.Uninstalling`.
    fn set_uninstalling(&self, on: bool);
    /// `Engine.WaitsForRestart`: installed with `--no-start`, the service runs after the restart.
    fn set_waits_for_restart(&self, on: bool);
    /// `Engine.KeepAdapterOnStop`: set by `--stop` before Setup replaces the files, so an update
    /// keeps the adapter on WinUSB.
    fn keep_adapter_on_stop(&self) -> bool;
    fn set_keep_adapter_on_stop(&self, on: bool);
    /// `UsbIpServer.SetShutdownTask`.
    fn set_usbip_shutdown_task(&self, on: bool);
    /// `--replug`: `RadioDriver.Find` and `RadioDriver.CyclePort`; false without an adapter or
    /// when the cycle failed.
    fn replug(&self) -> bool;
    /// `RadioDriver.StoredInstance`: the adapter's device instance, when one was taken over.
    fn stored_instance(&self) -> Option<String>;
    /// `RadioDriver.IsPresent`.
    fn is_present(&self, instance: &str) -> bool;
    /// `RadioDriver.IsOnWinUsb`.
    fn is_on_winusb(&self, instance: &str) -> bool;
    /// A new engine for the service (`new Engine()`).
    fn create(&self) -> Box<dyn ServiceEngine>;
}

/// The running engine as the service host drives it (`Engine`).
pub trait ServiceEngine: Send + Sync {
    fn start(&self);
    /// Stops everything; `restore_native` also gives the adapter back to Windows.
    fn stop(&self, restore_native: bool);
    fn on_suspend(&self);
    fn on_resume(&self);
}

/// PLACEHOLDER until `engine.rs`, `radio_driver.rs` and `usbip.rs` are ported: does nothing and
/// reports failure, so no command claims a change it did not make.
pub struct Unported;

impl Unported {
    fn note(what: &str) { log::warn!(target: "service", "{what}: not ported yet"); }
}

impl EngineHooks for Unported {
    fn restore_native(&self) -> bool {
        Self::note("restore native");
        false
    }

    fn guard_tripped(&self) -> bool { false }

    fn set_guard_tripped(&self, _: bool) { Self::note("guard flag"); }

    fn set_uninstalling(&self, _: bool) { Self::note("uninstalling flag"); }

    fn set_waits_for_restart(&self, _: bool) { Self::note("waits-for-restart flag"); }

    fn keep_adapter_on_stop(&self) -> bool { false }

    fn set_keep_adapter_on_stop(&self, _: bool) { Self::note("keep-adapter flag"); }

    fn set_usbip_shutdown_task(&self, _: bool) { Self::note("usbip shutdown task"); }

    fn replug(&self) -> bool {
        Self::note("replug");
        false
    }

    fn stored_instance(&self) -> Option<String> { None }

    fn is_present(&self, _: &str) -> bool { false }

    fn is_on_winusb(&self, _: &str) -> bool { false }

    fn create(&self) -> Box<dyn ServiceEngine> { Box::new(Unported) }
}

impl ServiceEngine for Unported {
    fn start(&self) { Self::note("engine start"); }

    fn stop(&self, _: bool) { Self::note("engine stop"); }

    fn on_suspend(&self) {}

    fn on_resume(&self) {}
}

/// The engine behind the command line and the service: swap [`Unported`] for the real one here.
fn hooks() -> &'static dyn EngineHooks { &Unported }

// Command line

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// `--install [--no-start]`: create or update the service, start it unless `--no-start`.
    Install { start: bool },
    /// `--stop`: stop the service, keeping the adapter on WinUSB (before Setup replaces files).
    Stop,
    Uninstall,
    /// `--restore-native`: give the adapter back to Windows' driver.
    RestoreNative,
    /// `--replug`: cycle the adapter's USB port.
    Replug,
    /// `--guard`: the SCM's third-failure action.
    Guard,
    Status,
    /// No arguments: run as the service.
    Run,
    Usage,
}

/// The first argument picks the command; `--no-start` counts anywhere.
pub fn parse_command(args: &[String]) -> Command {
    match args.first().map(String::as_str) {
        Some("--install") => Command::Install { start: !args.iter().any(|a| a == "--no-start") },
        Some("--stop") => Command::Stop,
        Some("--uninstall") => Command::Uninstall,
        Some("--restore-native") => Command::RestoreNative,
        Some("--replug") => Command::Replug,
        Some("--guard") => Command::Guard,
        Some("--status") => Command::Status,
        None => Command::Run,
        Some(_) => Command::Usage,
    }
}

pub fn main() -> i32 {
    install_logger();
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let code = match parse_command(&args) {
        Command::Install { start } => install(start),
        Command::Stop => stop(true),
        Command::Uninstall => uninstall(),
        Command::RestoreNative => i32::from(!hooks().restore_native()),
        Command::Replug => i32::from(!hooks().replug()),
        Command::Guard => guard(),
        Command::Status => status(),
        Command::Run => run_service(),
        Command::Usage => {
            eprintln!("{USAGE}");
            2
        }
    };
    log::logger().flush();
    code
}

/// The SCM's recovery after the third failure in 10 minutes: gives the adapter back to Windows,
/// then starts the service again; it stays native and serves the app's status pipe, so the app
/// can show it and retry.
fn guard() -> i32 {
    log::warn!(target: "guard", "the service keeps failing: giving the adapter back to Windows");
    hooks().set_guard_tripped(true);
    let restored = hooks().restore_native();
    if let Err(e) = start_service() {
        log::warn!(target: "guard", "service not started: {e}");
    }
    i32::from(!restored)
}

// Logger

static LOG: OnceLock<LogFile> = OnceLock::new();

/// The `log` crate's logger: INFO, WARN and ERROR to the service log, the target as the area
/// (`log::info!(target: "pipe", ...)` writes `INFO  [pipe] ...`).
struct ServiceLogger;

static LOGGER: ServiceLogger = ServiceLogger;

/// The level as the log writes it.
pub fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARN",
        Level::Info => "INFO",
        Level::Debug => "DEBUG",
        Level::Trace => "TRACE",
    }
}

impl Log for ServiceLogger {
    fn enabled(&self, metadata: &Metadata) -> bool { metadata.level() <= Level::Info }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            // The file and its writer thread start with the first entry, as the C# static class does.
            let log = LOG.get_or_init(|| LogFile::new(log_file::default_path()));
            log.add(level_name(record.level()), record.target(), &record.args().to_string());
        }
    }

    fn flush(&self) {
        if let Some(log) = LOG.get() {
            log.flush();
        }
    }
}

/// Installs the logger, flushing it on a panic too (the C# flushes on process exit and on an
/// unhandled exception).
fn install_logger() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        LOGGER.flush();
        default(info);
    }));
}

// ServiceSetup

/// This executable, quoted (`binPath=` and the failure command).
fn quoted_exe() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    format!("\"{exe}\"")
}

fn args(list: &[&str]) -> Vec<String> { list.iter().map(|s| (*s).to_owned()).collect() }

/// `sc create` (or `sc config` when the service exists): auto start as LocalSystem.
pub fn install_args(exists: bool, bin: &str) -> Vec<String> {
    let verb = if exists { "config" } else { "create" };
    args(&[verb, NAME, "binPath=", bin, "start=", "auto", "obj=", "LocalSystem", "DisplayName=", DISPLAY_NAME])
}

pub fn description_args() -> Vec<String> { args(&["description", NAME, DESCRIPTION]) }

/// Restart after 1 s, then 5 s; the third failure within 10 minutes gives the adapter back (`--guard`).
pub fn failure_args(bin: &str) -> Vec<String> {
    let command = format!("{bin} --guard");
    args(&["failure", NAME, "reset=", "600", "actions=", "restart/1000/restart/5000/run/0", "command=", &command])
}

/// Failure actions also when the service stops with an error, not only when it crashes.
pub fn failure_flag_args() -> Vec<String> { args(&["failureflag", NAME, "1"]) }

pub fn delete_args() -> Vec<String> { args(&["delete", NAME]) }

/// Runs `sc.exe` without a window; prints its output on failure. The exit code.
fn run_sc(args: &[String]) -> i32 {
    let child = Process::new("sc.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let output = match child.and_then(|c| c.wait_with_output()) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("sc {}: {e}", args.first().map_or("", String::as_str));
            return 1;
        }
    };
    let code = output.status.code().unwrap_or(1);
    if code != 0 {
        eprintln!("sc {}: {}", args.first().map_or("", String::as_str), String::from_utf8_lossy(&output.stdout).trim());
    }
    code
}

/// `--install`: creates or updates the service, then starts it unless `start` is false.
fn install(start: bool) -> i32 {
    let bin = quoted_exe();
    let exists = service_exists();
    let r = run_sc(&install_args(exists, &bin));
    if r != 0 {
        return r;
    }
    run_sc(&description_args());
    if run_sc(&failure_args(&bin)) != 0 || run_sc(&failure_flag_args()) != 0 {
        return 1;
    }
    let hooks = hooks();
    hooks.set_guard_tripped(false);
    hooks.set_uninstalling(false);
    hooks.set_waits_for_restart(!start);
    // Off before the restart after Setup: the task may also run while Windows starts, next to the first attach.
    hooks.set_usbip_shutdown_task(false);
    if !start {
        return 0;
    }
    let started = (|| -> Result<(), ScmError> {
        if query_state()? != SERVICE_RUNNING {
            start_service()?;
            wait_for_state(SERVICE_RUNNING, START_TIMEOUT)?;
        }
        Ok(())
    })();
    match started {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("start failed: {e}");
            1
        }
    }
}

/// `--stop`: stops the service and waits up to 60 s; 0 when it is not installed.
fn stop(keep_adapter: bool) -> i32 {
    let stopped = (|| -> Result<(), ScmError> {
        let state = query_state()?;
        if state != SERVICE_STOPPED && state != SERVICE_STOP_PENDING {
            hooks().set_keep_adapter_on_stop(keep_adapter);
            stop_service()?;
        }
        wait_for_state(SERVICE_STOPPED, STOP_TIMEOUT)
    })();
    match stopped {
        Ok(()) | Err(ScmError::Scm(_)) => 0, // not installed
        Err(ScmError::Timeout) => {
            eprintln!("{TIMEOUT_TEXT}");
            1
        }
    }
}

/// `--uninstall`: stops and deletes the service, gives the adapter back and removes the state.
fn uninstall() -> i32 {
    let hooks = hooks();
    hooks.set_uninstalling(true);
    let stopped = stop(false);
    if service_exists() && run_sc(&delete_args()) != 0 {
        return 1;
    }
    if stopped != 0 {
        return 1;
    }
    // usbip-win2 may stay installed for other devices.
    hooks.set_usbip_shutdown_task(true);
    // The state stays while an adapter could not be given back: --restore-native needs it.
    if !hooks.restore_native() {
        return 1;
    }
    let key = wide(STATE_KEY);
    // SAFETY: the key name is NUL-terminated.
    match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, key.as_ptr()) } {
        NO_ERROR | ERROR_FILE_NOT_FOUND => 0,
        e => {
            eprintln!("HKLM\\{STATE_KEY}: {}", io::Error::from_raw_os_error(e as i32));
            1
        }
    }
}

/// `ServiceControllerStatus`' names.
pub fn state_name(state: u32) -> String {
    match state {
        1 => "Stopped".into(),
        2 => "StartPending".into(),
        3 => "StopPending".into(),
        4 => "Running".into(),
        5 => "ContinuePending".into(),
        6 => "PausePending".into(),
        7 => "Paused".into(),
        other => other.to_string(),
    }
}

/// The lines `--status` prints.
pub fn status_lines(service: &str, instance: Option<&str>, present: bool, winusb: bool, guard_tripped: bool) -> [String; 3] {
    let driver = match instance {
        Some(_) if present && winusb => " (WinUSB)",
        Some(_) if present => " (native driver)",
        _ => "",
    };
    [
        format!("service: {service}"),
        format!("adapter: {}{driver}", instance.unwrap_or("none")),
        format!("guard tripped: {}", if guard_tripped { "True" } else { "False" }),
    ]
}

/// `--status`: the service's state, the adapter and the Guard.
fn status() -> i32 {
    let service = query_state().map_or_else(|_| "not installed".to_owned(), state_name);
    let hooks = hooks();
    let id = hooks.stored_instance();
    let present = id.as_deref().is_some_and(|i| hooks.is_present(i));
    let winusb = present && id.as_deref().is_some_and(|i| hooks.is_on_winusb(i));
    for line in status_lines(&service, id.as_deref(), present, winusb, hooks.guard_tripped()) {
        println!("{line}");
    }
    0
}

// SCM (ServiceController)

/// `InvalidOperationException` (not installed, refused) or `TimeoutException`.
#[derive(Debug)]
enum ScmError {
    Scm(io::Error),
    Timeout,
}

impl std::fmt::Display for ScmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scm(e) => write!(f, "service {NAME}: {e}"),
            Self::Timeout => f.write_str(TIMEOUT_TEXT),
        }
    }
}

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn open_service(access: u32) -> Result<(ScHandle, ScHandle), ScmError> {
    let name = wide(NAME);
    // SAFETY: plain calls; the handles are closed on drop.
    unsafe {
        let scm = OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return Err(ScmError::Scm(io::Error::last_os_error()));
        }
        let scm = ScHandle(scm);
        let svc = OpenServiceW(scm.0, name.as_ptr(), access);
        if svc.is_null() {
            return Err(ScmError::Scm(io::Error::last_os_error()));
        }
        Ok((scm, ScHandle(svc)))
    }
}

/// Whether the service is installed (other errors mean it exists but is not open to this user).
fn service_exists() -> bool {
    match open_service(SERVICE_QUERY_STATUS) {
        Ok(_) => true,
        Err(ScmError::Scm(e)) => e.raw_os_error() != Some(ERROR_SERVICE_DOES_NOT_EXIST as i32),
        Err(ScmError::Timeout) => true,
    }
}

fn query_state() -> Result<u32, ScmError> {
    let (_scm, svc) = open_service(SERVICE_QUERY_STATUS)?;
    // SAFETY: zero is a valid SERVICE_STATUS; the handle is open.
    let mut s: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { QueryServiceStatus(svc.0, &mut s) } == 0 {
        return Err(ScmError::Scm(io::Error::last_os_error()));
    }
    Ok(s.dwCurrentState)
}

fn start_service() -> Result<(), ScmError> {
    let (_scm, svc) = open_service(SERVICE_START)?;
    // SAFETY: the handle is open; no arguments.
    if unsafe { StartServiceW(svc.0, 0, ptr::null()) } == 0 {
        return Err(ScmError::Scm(io::Error::last_os_error()));
    }
    Ok(())
}

fn stop_service() -> Result<(), ScmError> {
    let (_scm, svc) = open_service(SERVICE_STOP)?;
    // SAFETY: zero is a valid SERVICE_STATUS; the handle is open.
    let mut s: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut s) } == 0 {
        return Err(ScmError::Scm(io::Error::last_os_error()));
    }
    Ok(())
}

fn wait_for_state(state: u32, timeout: Duration) -> Result<(), ScmError> {
    let deadline = Instant::now() + timeout;
    loop {
        if query_state()? == state {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ScmError::Timeout);
        }
        thread::sleep(POLL);
    }
}

// The service host (WPodsService : ServiceBase)

enum Control {
    Stop,
    Shutdown,
}

struct Host {
    status: usize,
    checkpoint: AtomicU32,
    controls: Mutex<mpsc::Sender<Control>>,
    engine: Mutex<Option<Arc<dyn ServiceEngine>>>,
}

static HOST: OnceLock<Host> = OnceLock::new();

impl Host {
    fn report(&self, state: u32, accepted: u32, wait_hint: u32) {
        let checkpoint = if wait_hint == 0 { 0 } else { self.checkpoint.fetch_add(1, Ordering::SeqCst) + 1 };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: checkpoint,
            dwWaitHint: wait_hint,
        };
        // SAFETY: the handle came from RegisterServiceCtrlHandlerExW.
        unsafe { SetServiceStatus(self.status as SERVICE_STATUS_HANDLE, &status) };
    }

    fn engine(&self) -> Option<Arc<dyn ServiceEngine>> { lock(&self.engine).clone() }
}

/// Runs as the service until the SCM stops it; 0 also when not started by the SCM.
fn run_service() -> i32 {
    let mut name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: ptr::null_mut(), lpServiceProc: None },
    ];
    // SAFETY: the table and the name outlive the dispatcher, which returns when the service stopped.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        eprintln!("cannot start the service from the command line: install it and start it with the SCM ({})", io::Error::last_os_error());
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(NAME);
    // SAFETY: the name is NUL-terminated; the handler is a plain function.
    let handle = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), ptr::null()) };
    if handle.is_null() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let host = HOST.get_or_init(|| Host {
        status: handle as usize,
        checkpoint: AtomicU32::new(0),
        controls: Mutex::new(tx),
        engine: Mutex::new(None),
    });
    host.report(SERVICE_START_PENDING, 0, 0);
    on_start(host);
    host.report(SERVICE_RUNNING, SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_POWEREVENT, 0);
    let engine = host.engine();
    match rx.recv() {
        Ok(Control::Shutdown) => {
            log::info!(target: "service", "shutdown");
            if let Some(e) = engine {
                e.stop(false);
            }
        }
        Ok(Control::Stop) | Err(_) => {
            log::info!(target: "service", "stop");
            host.report(SERVICE_STOP_PENDING, 0, STOP_WAIT_HINT_MS);
            if let Some(e) = engine {
                e.stop(!hooks().keep_adapter_on_stop());
            }
        }
    }
    LOGGER.flush();
    host.report(SERVICE_STOPPED, 0, 0);
}

fn on_start(host: &Host) {
    // 1 ms timer resolution for the mic's 1 ms isochronous pacing.
    // SAFETY: plain call.
    unsafe { timeBeginPeriod(1) };
    // The C# logs its 4-part assembly version.
    log::info!(target: "service", "start, version {}.0", env!("CARGO_PKG_VERSION"));
    let engine: Arc<dyn ServiceEngine> = Arc::from(hooks().create());
    *lock(&host.engine) = Some(Arc::clone(&engine));
    engine.start();
}

/// `PowerBroadcastStatus`' names.
pub fn power_status_name(event: u32) -> String {
    match event {
        0 => "QuerySuspend".into(),
        2 => "QuerySuspendFailed".into(),
        4 => "Suspend".into(),
        6 => "ResumeCritical".into(),
        7 => "ResumeSuspend".into(),
        9 => "BatteryLow".into(),
        10 => "PowerStatusChange".into(),
        11 => "OemEvent".into(),
        18 => "ResumeAutomatic".into(),
        other => other.to_string(),
    }
}

const PBT_APMSUSPEND: u32 = 4;
const PBT_APMRESUMESUSPEND: u32 = 7;
const PBT_APMRESUMEAUTOMATIC: u32 = 18;

unsafe extern "system" fn control_handler(control: u32, event: u32, _data: *mut c_void, _context: *mut c_void) -> u32 {
    let Some(host) = HOST.get() else { return ERROR_CALL_NOT_IMPLEMENTED };
    match control {
        SERVICE_CONTROL_STOP => {
            host.report(SERVICE_STOP_PENDING, 0, 0);
            let _ = lock(&host.controls).send(Control::Stop);
            NO_ERROR
        }
        SERVICE_CONTROL_SHUTDOWN => {
            let _ = lock(&host.controls).send(Control::Shutdown);
            NO_ERROR
        }
        SERVICE_CONTROL_POWEREVENT => {
            log::info!(target: "service", "power: {}", power_status_name(event));
            match (event, host.engine()) {
                (PBT_APMSUSPEND, Some(e)) => e.on_suspend(),
                (PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC, Some(e)) => e.on_resume(),
                _ => {}
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &[&str]) -> Command { parse_command(&args(list)) }

    #[test]
    fn command_line() {
        assert_eq!(parse(&[]), Command::Run);
        assert_eq!(parse(&["--install"]), Command::Install { start: true });
        assert_eq!(parse(&["--install", "--no-start"]), Command::Install { start: false });
        assert_eq!(parse(&["--install", "x", "--no-start"]), Command::Install { start: false });
        assert_eq!(parse(&["--stop"]), Command::Stop);
        assert_eq!(parse(&["--uninstall"]), Command::Uninstall);
        assert_eq!(parse(&["--restore-native"]), Command::RestoreNative);
        assert_eq!(parse(&["--replug"]), Command::Replug);
        assert_eq!(parse(&["--guard"]), Command::Guard);
        assert_eq!(parse(&["--status", "extra"]), Command::Status);
        assert_eq!(parse(&["--no-start", "--install"]), Command::Usage);
        assert_eq!(parse(&["--INSTALL"]), Command::Usage);
        assert_eq!(parse(&["status"]), Command::Usage);
        assert_eq!(parse(&[""]), Command::Usage);
    }

    #[test]
    fn sc_arguments_match_service_setup() {
        let bin = r#""C:\Program Files\wair-pods\WPods.Service.exe""#;
        assert_eq!(
            install_args(false, bin),
            [
                "create",
                "WPodsService",
                "binPath=",
                bin,
                "start=",
                "auto",
                "obj=",
                "LocalSystem",
                "DisplayName=",
                "wair-pods Bluetooth Service"
            ]
        );
        assert_eq!(install_args(true, bin)[0], "config");
        assert_eq!(install_args(true, bin)[1..], install_args(false, bin)[1..]);
        assert_eq!(
            description_args(),
            ["description", "WPodsService", "Runs the Bluetooth adapter for wair-pods: the AirPods control channel and the wair-pods microphone."]
        );
        assert_eq!(
            failure_args(bin),
            [
                "failure",
                "WPodsService",
                "reset=",
                "600",
                "actions=",
                "restart/1000/restart/5000/run/0",
                "command=",
                r#""C:\Program Files\wair-pods\WPods.Service.exe" --guard"#
            ]
        );
        assert_eq!(failure_flag_args(), ["failureflag", "WPodsService", "1"]);
        assert_eq!(delete_args(), ["delete", "WPodsService"]);
        assert!(quoted_exe().starts_with('"') && quoted_exe().ends_with(".exe\""));
    }

    #[test]
    fn status_output() {
        assert_eq!(status_lines("not installed", None, false, false, false), ["service: not installed", "adapter: none", "guard tripped: False"]);
        assert_eq!(status_lines("Running", Some(r"USB\VID_0BDA&PID_8771\1"), true, true, false)[1], r"adapter: USB\VID_0BDA&PID_8771\1 (WinUSB)");
        assert_eq!(status_lines("Running", Some("X"), true, false, true), ["service: Running", "adapter: X (native driver)", "guard tripped: True"]);
        assert_eq!(status_lines("Stopped", Some("X"), false, false, false)[1], "adapter: X");
        assert_eq!(state_name(SERVICE_RUNNING), "Running");
        assert_eq!(state_name(SERVICE_STOP_PENDING), "StopPending");
        assert_eq!(state_name(SERVICE_STOPPED), "Stopped");
        assert_eq!(state_name(SERVICE_START_PENDING), "StartPending");
    }

    #[test]
    fn power_and_level_names() {
        assert_eq!(power_status_name(PBT_APMSUSPEND), "Suspend");
        assert_eq!(power_status_name(PBT_APMRESUMESUSPEND), "ResumeSuspend");
        assert_eq!(power_status_name(PBT_APMRESUMEAUTOMATIC), "ResumeAutomatic");
        assert_eq!(power_status_name(10), "PowerStatusChange");
        assert_eq!(power_status_name(32787), "32787");
        assert_eq!(level_name(Level::Info), "INFO");
        assert_eq!(level_name(Level::Warn), "WARN");
        assert_eq!(level_name(Level::Error), "ERROR");
        assert!(LOGGER.enabled(&Metadata::builder().level(Level::Info).build()));
        assert!(!LOGGER.enabled(&Metadata::builder().level(Level::Debug).build()));
    }
}
