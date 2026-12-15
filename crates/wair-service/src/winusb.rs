//! WinUSB access (`WinUsb.cs`): the URB the USB/IP links pass around, a device bound to Windows'
//! in-box WinUSB driver, and its isochronous pipes (Bluetooth SCO for Hands-Free).

// Called by the engine, radio link and mic device, which are ported after this module.

use std::alloc::{self, Layout};
use std::collections::HashMap;
use std::io;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Devices::Usb::{
    USB_INTERFACE_DESCRIPTOR, USBD_ISO_PACKET_DESCRIPTOR, WINUSB_INTERFACE_HANDLE,
    WINUSB_PIPE_INFORMATION, WINUSB_SETUP_PACKET, WinUsb_AbortPipe, WinUsb_ControlTransfer,
    WinUsb_Free, WinUsb_GetAssociatedInterface, WinUsb_GetCurrentAlternateSetting,
    WinUsb_GetDescriptor, WinUsb_GetOverlappedResult, WinUsb_Initialize,
    WinUsb_QueryDeviceInformation, WinUsb_QueryInterfaceSettings, WinUsb_QueryPipe,
    WinUsb_ReadIsochPipeAsap, WinUsb_ReadPipe, WinUsb_RegisterIsochBuffer, WinUsb_ResetPipe,
    WinUsb_SetCurrentAlternateSetting, WinUsb_SetPowerPolicy, WinUsb_UnregisterIsochBuffer,
    WinUsb_WriteIsochPipeAsap, WinUsb_WritePipe,
};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, ResetEvent, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::System::WindowsProgramming::QueryInterruptTimePrecise;

use crate::registry::wide;
use crate::usbip;

/// One USB/IP request from Windows (or one of the service's own ACL packets when `internal`).
/// Shared as `Arc<Urb>` between the link's reader, its pipe workers and the iso completers.
#[derive(Default)]
pub(crate) struct Urb {
    pub(crate) seq: u32,
    /// Endpoint address: 0 = control, bit 7 = IN.
    pub(crate) pipe: u8,
    pub(crate) is_in: bool,
    pub(crate) length: u32,
    /// OUT data; for control transfers the 8-byte setup packet first.
    pub(crate) data: Vec<u8>,
    pub(crate) cancelled: AtomicBool,
    pub(crate) running: AtomicBool,
    /// Its RET_SUBMIT was sent (non-isochronous only). The mutex is the lock on the URB that both the
    /// completion and an unlink take.
    pub(crate) completed: Mutex<bool>,
    /// Isochronous only: the 16-byte USB/IP packet descriptors and their count.
    pub(crate) iso_descriptors: Option<Vec<u8>>,
    pub(crate) packets: usize,
    pub(crate) start_frame: u32,
    pub(crate) overlapped: AtomicPtr<OVERLAPPED>,
    /// Control only: an HCI command that waits while the HCI proxy holds commands for call audio.
    pub(crate) held: bool,
    /// The service's own ACL OUT packets (one L2CAP PDU, already fragmented); no RET goes to Windows.
    pub(crate) internal: bool,
    pub(crate) fragments: Option<Vec<Vec<u8>>>,
}

/// Result of one isochronous transfer: IN data as the controller placed it, per-packet offset,
/// length, USBD status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IsoResult {
    pub(crate) data: Vec<u8>,
    pub(crate) offsets: Vec<i32>,
    pub(crate) actual: Vec<i32>,
    pub(crate) status: Vec<i32>,
}

/// A WinUSB interface handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interface(WINUSB_INTERFACE_HANDLE);

// SAFETY: WinUSB interface handles may be used from any thread.
unsafe impl Send for Interface {}
// SAFETY: as above; WinUSB serializes what needs it.
unsafe impl Sync for Interface {}

#[cfg(test)]
impl Interface {
    /// A stand-in handle for fakes; never passed to WinUSB.
    pub(crate) fn fake(n: usize) -> Interface {
        Interface(n as WINUSB_INTERFACE_HANDLE)
    }
}

const ERROR_IO_PENDING: i32 = 997;
const ERROR_INVALID_HANDLE: i32 = 6;
const ERROR_INVALID_PARAMETER: i32 = 87;

fn last_error() -> i32 {
    // SAFETY: reads the calling thread's last-error value.
    unsafe { GetLastError() as i32 }
}

/// Uppercase hex without separators, as `Convert.ToHexString`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

/// A USB device bound to Windows' in-box WinUSB driver; transfers return Win32 errors instead of
/// failing. Shared as `Arc<WinUsbDevice>`; `dispose` releases it while others still hold it.
pub(crate) struct WinUsbDevice {
    file: HANDLE,
    interfaces: Vec<Interface>,
    disposed: AtomicBool,
    /// Pipe id (endpoint address) -> interface whose current alternate setting has it. Replaced as a whole.
    pipes: RwLock<HashMap<u8, Interface>>,
    device_descriptor: [u8; 18],
    config_descriptor: Vec<u8>,
    is_function: bool,
    serial: String,
}

// SAFETY: the file and interface handles may be used from any thread; mutable state is behind locks
// and atomics.
unsafe impl Send for WinUsbDevice {}
// SAFETY: as above.
unsafe impl Sync for WinUsbDevice {}

impl WinUsbDevice {
    pub(crate) const ERROR_ABORTED: i32 = 995;

    /// String index of the virtual adapter's serial. Not 0xEE: Windows reads that index on first
    /// enumeration for a Microsoft OS descriptor, and anything else there fails the enumeration.
    pub(crate) const SERIAL_INDEX: u8 = 0xE0;

    /// Opens the device at `path`. With `function`, it is one function of a combined device:
    /// descriptors show only its interfaces (see `is_function`). `serial` is the virtual adapter's
    /// serial, never the real one's: many models give every unit the same serial, and the real
    /// adapter stays present with it. Windows names the adapter by it, not by its usbip-win2 port, so
    /// its devices, audio endpoints and their settings keep their IDs on any port.
    pub(crate) fn open(path: &str, function: bool, serial: &str) -> io::Result<WinUsbDevice> {
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; no security attributes or template.
        let file = unsafe {
            CreateFileW(
                name.as_ptr(),
                0xC000_0000, // GENERIC_READ | GENERIC_WRITE
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut dev = WinUsbDevice {
            file,
            interfaces: Vec::new(),
            disposed: AtomicBool::new(false),
            pipes: RwLock::new(HashMap::new()),
            device_descriptor: [0; 18],
            config_descriptor: Vec::new(),
            is_function: false,
            serial: String::new(),
        };
        // On error, dropping `dev` frees what was opened.
        let mut first: WINUSB_INTERFACE_HANDLE = ptr::null_mut();
        // SAFETY: `file` is an open overlapped device handle; `first` receives the interface handle.
        if unsafe { WinUsb_Initialize(file, &mut first) } == 0 {
            return Err(io::Error::last_os_error());
        }
        dev.interfaces.push(Interface(first));
        for i in 0u8.. {
            let mut assoc: WINUSB_INTERFACE_HANDLE = ptr::null_mut();
            // SAFETY: `first` is a valid interface handle; `assoc` receives the associated one.
            if unsafe { WinUsb_GetAssociatedInterface(first, i, &mut assoc) } == 0 {
                break;
            }
            dev.interfaces.push(Interface(assoc));
        }
        let mut got = 0u32;
        // SAFETY: the buffer holds 18 bytes.
        if unsafe {
            WinUsb_GetDescriptor(
                first,
                1,
                0,
                0,
                dev.device_descriptor.as_mut_ptr(),
                18,
                &mut got,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut head = [0u8; 9];
        // SAFETY: the buffer holds 9 bytes.
        if unsafe { WinUsb_GetDescriptor(first, 2, 0, 0, head.as_mut_ptr(), 9, &mut got) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut config = vec![0u8; usize::from(u16::from_le_bytes([head[2], head[3]]))];
        // SAFETY: the buffer holds `config.len()` bytes.
        if unsafe {
            WinUsb_GetDescriptor(
                first,
                2,
                0,
                0,
                config.as_mut_ptr(),
                config.len() as u32,
                &mut got,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        log::info!(
            "usb: opened {path}: device descriptor {}, configuration {}, {} interfaces",
            hex(&dev.device_descriptor),
            hex(&config),
            dev.interfaces.len()
        );
        dev.config_descriptor = config;
        // Never suspend the adapter on idle: Bluetooth links stay up while USB is quiet (Linux btusb
        // refuses autosuspend with connections), and some controllers lose their firmware when suspended.
        let off = 0u8;
        // SAFETY: AUTO_SUSPEND takes one byte.
        if unsafe { WinUsb_SetPowerPolicy(first, 0x81, 1, (&raw const off).cast()) } == 0 {
            log::warn!(
                "usb: auto-suspend not turned off: Win32 error {}",
                last_error()
            );
        }
        if function {
            dev.show_function_only();
        }
        clamp_usb_version(&mut dev.device_descriptor);
        dev.device_descriptor[16] = Self::SERIAL_INDEX;
        dev.serial = serial.to_owned();
        dev.map_pipes();
        Ok(dev)
    }

    /// Rebuilds the device and configuration descriptors for this function alone.
    fn show_function_only(&mut self) {
        let mut numbers = Vec::new();
        for &h in &self.interfaces {
            let mut desc = USB_INTERFACE_DESCRIPTOR::default();
            // SAFETY: `desc` is a 9-byte interface descriptor buffer.
            if unsafe { WinUsb_QueryInterfaceSettings(h.0, 0, &mut desc) } != 0 {
                numbers.push(desc.bInterfaceNumber);
            }
        }
        self.config_descriptor = function_descriptors(
            &mut self.device_descriptor,
            &self.config_descriptor,
            &numbers,
        );
        self.is_function = true;
        let composite = numbers.len() > 1;
        log::info!(
            "usb: function of a combined device: interfaces {} shown as 0..{}{}",
            numbers
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(","),
            numbers.len() as i32 - 1,
            if composite { ", composite" } else { "" }
        );
    }

    /// Win32 errors that mean the device is gone (unplugged, re-enumerated, or taken by another driver).
    pub(crate) fn is_device_lost(error: i32) -> bool {
        matches!(error, 2 | 6 | 22 | 433 | 1167)
    }

    /// The device file handle (for `CancelIoEx` and removal notifications).
    pub(crate) fn file(&self) -> HANDLE {
        self.file
    }

    pub(crate) fn device_descriptor(&self) -> &[u8; 18] {
        &self.device_descriptor
    }

    pub(crate) fn config_descriptor(&self) -> &[u8] {
        &self.config_descriptor
    }

    pub(crate) fn interfaces(&self) -> &[Interface] {
        &self.interfaces
    }

    pub(crate) fn first_interface(&self) -> Interface {
        self.interfaces[0]
    }

    /// Opened on one function of a combined device: descriptors show only its interfaces, renumbered
    /// from 0 in WinUSB order, as a composite device with one Bluetooth function when it has several,
    /// else as a plain Bluetooth device.
    pub(crate) fn is_function(&self) -> bool {
        self.is_function
    }

    /// The virtual adapter's serial (see `open`).
    pub(crate) fn serial(&self) -> &str {
        &self.serial
    }

    pub(crate) fn try_get_pipe_interface(&self, pipe: u8) -> Option<Interface> {
        self.pipes.read().unwrap().get(&pipe).copied()
    }

    /// Maps the pipes of every interface's current alternate setting to that interface.
    pub(crate) fn map_pipes(&self) {
        let mut map = HashMap::new();
        for &h in &self.interfaces {
            let Some((alt, desc)) = current_setting(h) else {
                continue;
            };
            for p in 0..desc.bNumEndpoints {
                if let Some(info) = query_pipe(h, alt, p) {
                    map.insert(info.PipeId, h);
                }
            }
        }
        *self.pipes.write().unwrap() = map;
    }

    /// The isochronous IN and OUT pipes of the interface's current alternate setting (0 when it has none).
    pub(crate) fn iso_pipes(&self, interface_index: usize) -> (u8, u8) {
        let mut input = 0;
        let mut output = 0;
        let h = self.interfaces[interface_index];
        let Some((alt, desc)) = current_setting(h) else {
            return (0, 0);
        };
        for p in 0..desc.bNumEndpoints {
            // PipeType 1 = isochronous.
            if let Some(info) = query_pipe(h, alt, p)
                && info.PipeType == 1
            {
                if info.PipeId & 0x80 != 0 {
                    input = info.PipeId;
                } else {
                    output = info.PipeId;
                }
            }
        }
        (input, output)
    }

    /// Maximum bytes per interval of `pipe` in the interface's current alternate setting, 0 if none.
    pub(crate) fn max_bytes_per_interval(iface: Interface, pipe: u8) -> usize {
        let Some((alt, desc)) = current_setting(iface) else {
            return 0;
        };
        for p in 0..desc.bNumEndpoints {
            if let Some(info) = query_pipe(iface, alt, p)
                && info.PipeId == pipe
            {
                return usize::from(info.MaximumPacketSize);
            }
        }
        0
    }

    /// Sends a control request (`setup` = the 8-byte setup packet, little-endian); one for an
    /// interface goes through that interface's handle, as WinUSB puts the handle's interface number
    /// (the device's own) into wIndex. Returns the Win32 error (0 = ok) and the bytes transferred.
    pub(crate) fn control(&self, setup: u64, buffer: &mut [u8]) -> (i32, u32) {
        if self.disposed.load(Ordering::SeqCst) {
            return (ERROR_INVALID_HANDLE, 0);
        }
        let iface = self.interfaces[control_interface_index(setup, self.interfaces.len())];
        let s = setup.to_le_bytes();
        let packet = WINUSB_SETUP_PACKET {
            RequestType: s[0],
            Request: s[1],
            Value: u16::from_le_bytes([s[2], s[3]]),
            Index: u16::from_le_bytes([s[4], s[5]]),
            Length: u16::from_le_bytes([s[6], s[7]]),
        };
        let mut got = 0u32;
        // SAFETY: `buffer` is valid for its length; the call is synchronous (no OVERLAPPED).
        let ok = unsafe {
            WinUsb_ControlTransfer(
                iface.0,
                packet,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut got,
                ptr::null(),
            )
        };
        (if ok != 0 { 0 } else { last_error() }, got)
    }

    /// Reads from a bulk or interrupt pipe; returns the Win32 error (0 = ok) and the bytes read.
    pub(crate) fn read(&self, iface: Interface, pipe: u8, buffer: &mut [u8]) -> (i32, u32) {
        if self.disposed.load(Ordering::SeqCst) {
            return (ERROR_INVALID_HANDLE, 0);
        }
        let mut got = 0u32;
        // SAFETY: `buffer` is valid for its length; synchronous.
        let ok = unsafe {
            WinUsb_ReadPipe(
                iface.0,
                pipe,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut got,
                ptr::null(),
            )
        };
        (if ok != 0 { 0 } else { last_error() }, got)
    }

    /// Writes to a bulk or interrupt pipe; returns the Win32 error (0 = ok) and the bytes written.
    pub(crate) fn write(&self, iface: Interface, pipe: u8, data: &[u8]) -> (i32, u32) {
        if self.disposed.load(Ordering::SeqCst) {
            return (ERROR_INVALID_HANDLE, 0);
        }
        let mut got = 0u32;
        // SAFETY: `data` is valid for its length; synchronous.
        let ok = unsafe {
            WinUsb_WritePipe(
                iface.0,
                pipe,
                data.as_ptr(),
                data.len() as u32,
                &mut got,
                ptr::null(),
            )
        };
        (if ok != 0 { 0 } else { last_error() }, got)
    }

    /// USB/IP speed of the device (1 low, 2 full, 3 high), as WinUSB reports it; full speed if unknown.
    pub(crate) fn speed(&self) -> u32 {
        let mut speed = 0u8;
        let mut length = 1u32;
        // SAFETY: DEVICE_SPEED (1) writes one byte.
        let ok = unsafe {
            WinUsb_QueryDeviceInformation(
                self.first_interface().0,
                1,
                &mut length,
                (&raw mut speed).cast(),
            )
        };
        if ok != 0 && (1..=3).contains(&speed) {
            u32::from(speed)
        } else {
            2
        }
    }

    pub(crate) fn abort(iface: Interface, pipe: u8) {
        // SAFETY: a WinUSB interface handle and pipe id; failure is ignored as in the original.
        unsafe { WinUsb_AbortPipe(iface.0, pipe) };
    }

    pub(crate) fn reset(iface: Interface, pipe: u8) {
        // SAFETY: as above.
        unsafe { WinUsb_ResetPipe(iface.0, pipe) };
    }

    /// Selects an alternate setting and maps the pipes again; returns the Win32 error (0 = ok).
    pub(crate) fn set_alternate(&self, interface_index: usize, alt: u8) -> i32 {
        if interface_index >= self.interfaces.len() {
            return ERROR_INVALID_PARAMETER;
        }
        // SAFETY: a valid interface handle.
        if unsafe { WinUsb_SetCurrentAlternateSetting(self.interfaces[interface_index].0, alt) }
            == 0
        {
            return last_error();
        }
        self.map_pipes();
        0
    }

    /// Frees the interfaces and closes the device (once). Transfers afterwards fail with
    /// ERROR_INVALID_HANDLE instead of using freed handles.
    pub(crate) fn dispose(&self) {
        if self.disposed.swap(true, Ordering::SeqCst) {
            return;
        }
        for &h in self.interfaces.iter().rev() {
            // SAFETY: each handle came from WinUsb_Initialize/GetAssociatedInterface and is freed once.
            unsafe { WinUsb_Free(h.0) };
        }
        // SAFETY: the file handle was opened by CreateFileW and is closed once.
        unsafe { CloseHandle(self.file) };
    }
}

impl Drop for WinUsbDevice {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn current_setting(h: Interface) -> Option<(u8, USB_INTERFACE_DESCRIPTOR)> {
    let mut alt = 0u8;
    let mut desc = USB_INTERFACE_DESCRIPTOR::default();
    // SAFETY: `alt` and `desc` are valid outputs for a valid interface handle.
    let ok = unsafe {
        WinUsb_GetCurrentAlternateSetting(h.0, &mut alt) != 0
            && WinUsb_QueryInterfaceSettings(h.0, alt, &mut desc) != 0
    };
    ok.then_some((alt, desc))
}

fn query_pipe(h: Interface, alt: u8, index: u8) -> Option<WINUSB_PIPE_INFORMATION> {
    let mut info = WINUSB_PIPE_INFORMATION::default();
    // SAFETY: `info` is a valid output.
    (unsafe { WinUsb_QueryPipe(h.0, alt, index, &mut info) } != 0).then_some(info)
}

/// Which interface handle carries a control request: the interface's own for an interface
/// recipient (low byte of wIndex) when it has one, else the first.
fn control_interface_index(setup: u64, interfaces: usize) -> usize {
    let target = (setup >> 32) as u8 as usize;
    if setup & 0x1F == 1 && target < interfaces {
        target
    } else {
        0
    }
}

/// USB 2.0 at most: a higher bcdUSB (some Intel adapters report 0x0250) makes Windows' hub driver
/// demand a BOS descriptor and apply stricter rules to the virtual device, which usbip-win2 shows as
/// High-Speed.
fn clamp_usb_version(device: &mut [u8; 18]) {
    if u16::from_le_bytes([device[2], device[3]]) > 0x0200 {
        device[2..4].copy_from_slice(&0x0200u16.to_le_bytes());
    }
}

/// The configuration descriptor of a combined device's function, its interfaces (`real`, in WinUSB
/// order) renumbered from 0; also rewrites the device descriptor's class.
fn function_descriptors(device: &mut [u8; 18], c: &[u8], real: &[u8]) -> Vec<u8> {
    let mut o: Vec<u8> = c[..c.len().min(9)].to_vec();
    // usbccgp leaves the interface association out of a function's configuration: one of several
    // interfaces gets a Bluetooth one back, so Windows enumerates it as composite with function MI_00
    // (as MediaTek's INF expects), and a renumbered one (Apple's MI_02) gets Windows' own driver.
    let composite = real.len() > 1;
    if composite {
        o.extend_from_slice(&[8, 0x0B, 0, real.len() as u8, 0xE0, 0x01, 0x01, 0]);
    }
    let mut current: Option<usize> = None;
    let mut at = usize::from(c.first().copied().unwrap_or(0));
    while at + 2 <= c.len() && c[at] > 0 {
        let length = usize::from(c[at]);
        let kind = c[at + 1];
        if kind != 0x0B {
            if kind == 0x04 {
                current = real.iter().position(|&n| n == c[at + 2]);
            }
            if let Some(index) = current {
                let mut d = c[at..at + length.min(c.len() - at)].to_vec();
                if kind == 0x04 {
                    d[2] = index as u8;
                }
                o.extend_from_slice(&d);
            }
        }
        at += length;
    }
    let total = o.len() as u16;
    o[2..4].copy_from_slice(&total.to_le_bytes());
    o[4] = real.len() as u8;
    o[7] &= !0x20; // no remote wakeup over USB/IP
    if composite {
        device[4] = 0xEF; // miscellaneous / common class / interface association
        device[5] = 0x02;
    } else {
        device[4] = 0xE0; // wireless controller / RF / Bluetooth programming interface
        device[5] = 0x01;
    }
    device[6] = 0x01;
    device[17] = 1;
    o
}

/// Called with an isochronous URB, its status (0 or a negative errno) and its result.
pub(crate) type IsoDone = Arc<dyn Fn(Arc<Urb>, i32, Option<IsoResult>) + Send + Sync>;

const SLOTS: usize = 64;
const SLOT_SIZE: usize = 4096;
const MAX_PACKETS: usize = 256;
/// A first start frame further than this from the system time means frame numbers are not
/// milliseconds since boot (another usbip-win2 version): OUT URBs then complete back to back instead.
const TIME_FRAME_TOLERANCE_MS: i64 = 1000;

/// The bytes an isochronous URB moves: IN reads every packet at full size, OUT writes its data.
fn transfer_length(u: &Urb, bytes_per_interval: usize) -> usize {
    if u.is_in {
        u.packets * bytes_per_interval
    } else {
        u.data.len()
    }
}

/// Where OUT URBs run, in frames (milliseconds since boot as usbip-win2 0.9.8.1 numbers them).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FrameClock {
    /// Whether Windows' start frames are milliseconds since boot (`None` until the first OUT URB).
    time_frames: Option<bool>,
    /// The frame after the last OUT URB.
    next_frame: i64,
}

impl FrameClock {
    /// The frame an OUT URB runs in: the one Windows asked for while frame numbers are milliseconds
    /// since boot, else right after the previous URB, as a host controller places an ASAP transfer;
    /// never before now. The flag is true when this call found frame numbers are not system time.
    fn frame_for(&mut self, asked: u32, now: i64) -> (i64, bool) {
        // Frame numbers are 32-bit: take the one nearest to now.
        let nearest = now + i64::from(asked.wrapping_sub(now as u32) as i32);
        let mut not_time = false;
        if self.time_frames.is_none() && asked != 0 {
            let time = (nearest - now).abs() <= TIME_FRAME_TOLERANCE_MS;
            self.time_frames = Some(time);
            not_time = !time;
        }
        let frame = if self.time_frames == Some(true) && asked != 0 {
            nearest
        } else {
            self.next_frame.max(now + 1)
        };
        (frame, not_time)
    }
}

/// Result of an isochronous OUT transfer with every packet counted as sent.
pub(crate) fn out_result(u: &Urb) -> IsoResult {
    let descriptors = u.iso_descriptors.as_deref().unwrap_or_default();
    let actual = (0..u.packets)
        .map(|i| usbip::u32_at(descriptors, 16 * i + 4) as i32)
        .collect();
    IsoResult {
        data: Vec::new(),
        offsets: vec![0; u.packets],
        actual,
        status: vec![0; u.packets],
    }
}

/// IN result from the controller's USBD_ISO_PACKET_DESCRIPTORs and the slot's data.
fn in_result(data: Vec<u8>, descriptors: &[USBD_ISO_PACKET_DESCRIPTOR]) -> IsoResult {
    IsoResult {
        data,
        offsets: descriptors.iter().map(|d| d.Offset as i32).collect(),
        actual: descriptors.iter().map(|d| d.Length as i32).collect(),
        status: descriptors.iter().map(|d| d.Status).collect(),
    }
}

/// The current USB frame number as usbip-win2 0.9.8.1 numbers frames:
/// `KeQueryInterruptTime() / 10000`, milliseconds since boot.
pub(crate) fn now_frame() -> i64 {
    let mut time = 0u64;
    // SAFETY: writes the interrupt time into `time`.
    unsafe { QueryInterruptTimePrecise(&mut time) };
    (time / 10_000) as i64
}

/// Native memory WinUSB transfers into; freed only once no transfer can still write into it.
struct IsoMemory {
    buffer: *mut u8,
    descriptors: *mut USBD_ISO_PACKET_DESCRIPTOR,
    overlapped: [*mut OVERLAPPED; SLOTS],
    registration: *mut core::ffi::c_void,
}

fn buffer_layout() -> Layout {
    Layout::from_size_align(SLOTS * SLOT_SIZE, 16).expect("valid layout")
}

fn descriptors_layout() -> Layout {
    Layout::array::<USBD_ISO_PACKET_DESCRIPTOR>(SLOTS * MAX_PACKETS).expect("valid layout")
}

impl IsoMemory {
    fn new() -> IsoMemory {
        // SAFETY: non-zero sizes; allocation failure aborts through handle_alloc_error.
        let buffer = unsafe { alloc::alloc(buffer_layout()) };
        // SAFETY: as above.
        let descriptors =
            unsafe { alloc::alloc(descriptors_layout()) }.cast::<USBD_ISO_PACKET_DESCRIPTOR>();
        if buffer.is_null() || descriptors.is_null() {
            alloc::handle_alloc_error(buffer_layout());
        }
        let mut overlapped = [ptr::null_mut(); SLOTS];
        for ov in &mut overlapped {
            // OVERLAPPED with a manual-reset event.
            // SAFETY: OVERLAPPED is plain data; all zeroes is its initial state.
            let mut o: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
            // SAFETY: no security attributes or name.
            o.hEvent = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            *ov = Box::into_raw(o);
        }
        IsoMemory {
            buffer,
            descriptors,
            overlapped,
            registration: ptr::null_mut(),
        }
    }

    /// Frees everything, once, and only when WinUSB can no longer write into it.
    unsafe fn free(&self) {
        for &ov in &self.overlapped {
            // SAFETY: the box and event were created in `new` and are freed once.
            unsafe {
                CloseHandle((*ov).hEvent);
                drop(Box::from_raw(ov));
            }
        }
        // SAFETY: allocated in `new` with these layouts, freed once.
        unsafe {
            alloc::dealloc(self.buffer, buffer_layout());
            alloc::dealloc(self.descriptors.cast(), descriptors_layout());
        }
    }
}

struct IsoShared {
    device: Arc<WinUsbDevice>,
    iface: Interface,
    pipe: u8,
    bytes_per_interval: usize,
    memory: IsoMemory,
    done: IsoDone,
    continuous_out: bool,
    urbs: AtomicI64,
    failed: AtomicI64,
    streaming: AtomicBool,
    closing: AtomicBool,
}

// SAFETY: the native memory is written by WinUSB and by the one submitter at a time (slot by slot),
// and read by the completer only after its transfer completed; handles may be used from any thread.
unsafe impl Send for IsoShared {}
// SAFETY: as above.
unsafe impl Sync for IsoShared {}

/// A URB in flight: its slot and, for OUT, the frame it ends in.
type Pending = (Arc<Urb>, usize, i64);

struct SubmitState {
    next: usize,
    clock: FrameClock,
    pending: Option<SyncSender<Pending>>,
}

/// One isochronous pipe (Bluetooth SCO for Hands-Free). URBs go to WinUSB at once, so several are in
/// flight as on a real host controller, and one thread completes them in order. OUT URBs complete
/// once the frames Windows scheduled them for have passed, as from a host controller: Windows paces
/// call audio by those completions. Must be closed before the alternate setting changes.
pub(crate) struct IsoPipe {
    shared: Arc<IsoShared>,
    submit: Mutex<SubmitState>,
    completer: Mutex<Option<(JoinHandle<()>, Receiver<()>)>>,
}

impl IsoPipe {
    /// Opens `pipe` on `iface`. With `continuous_out`, OUT writes join the previous one (data in every
    /// frame) instead of each starting anew.
    pub(crate) fn new(
        device: &Arc<WinUsbDevice>,
        iface: Interface,
        pipe: u8,
        done: IsoDone,
        continuous_out: bool,
    ) -> io::Result<IsoPipe> {
        let bytes_per_interval = WinUsbDevice::max_bytes_per_interval(iface, pipe);
        if bytes_per_interval == 0 {
            return Err(io::Error::other(format!(
                "pipe 0x{pipe:02X} has no bandwidth in the current alternate setting"
            )));
        }
        let mut memory = IsoMemory::new();
        // SAFETY: the buffer holds SLOTS * SLOT_SIZE bytes and lives until unregistered.
        if unsafe {
            WinUsb_RegisterIsochBuffer(
                iface.0,
                pipe,
                memory.buffer,
                (SLOTS * SLOT_SIZE) as u32,
                &mut memory.registration,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            // SAFETY: nothing was registered, so nothing can write into the memory.
            unsafe { memory.free() };
            return Err(error);
        }
        log::info!(target: "usb", "iso pipe 0x{pipe:02X} open, {bytes_per_interval} bytes per interval");
        let shared = Arc::new(IsoShared {
            device: device.clone(),
            iface,
            pipe,
            bytes_per_interval,
            memory,
            done,
            continuous_out,
            urbs: AtomicI64::new(0),
            failed: AtomicI64::new(0),
            streaming: AtomicBool::new(false),
            closing: AtomicBool::new(false),
        });
        let (pending, rx) = mpsc::sync_channel::<Pending>(SLOTS - 1);
        let (finished_tx, finished) = mpsc::channel::<()>();
        let thread_shared = shared.clone();
        let completer = thread::Builder::new()
            .name(format!("iso {pipe:02X}"))
            .spawn(move || {
                // SAFETY: raises the priority of the current thread.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
                complete(&thread_shared, rx);
                drop(finished_tx);
            })?;
        Ok(IsoPipe {
            shared,
            submit: Mutex::new(SubmitState {
                next: 0,
                clock: FrameClock::default(),
                pending: Some(pending),
            }),
            completer: Mutex::new(Some((completer, finished))),
        })
    }

    pub(crate) fn interface(&self) -> Interface {
        self.shared.iface
    }

    /// Starts an isochronous transfer (Windows' URBs and the service's own silence). Failures
    /// complete the URB through `done` with an errno.
    pub(crate) fn submit(&self, u: Arc<Urb>) {
        let s = &*self.shared;
        let failure = {
            let mut st = self.submit.lock().unwrap();
            self.start_locked(&mut st, &u)
        };
        if let Some(status) = failure {
            (s.done)(u, status, None);
        }
    }

    fn start_locked(&self, st: &mut SubmitState, u: &Arc<Urb>) -> Option<i32> {
        let s = &*self.shared;
        let slot = st.next;
        st.next = (st.next + 1) % SLOTS;
        let length = transfer_length(u, s.bytes_per_interval);
        if length > SLOT_SIZE || u.packets > MAX_PACKETS {
            log::warn!(
                "usb: iso 0x{:02X} URB too large ({length} bytes, {} packets)",
                s.pipe,
                u.packets
            );
            return Some(usbip::EOVERFLOW);
        }
        let ov = s.memory.overlapped[slot];
        // SAFETY: the slot's OVERLAPPED is not in use: at most SLOTS - 1 transfers are pending.
        unsafe {
            ResetEvent((*ov).hEvent);
            (*ov).Internal = 0;
            (*ov).InternalHigh = 0;
        }
        u.overlapped.store(ov, Ordering::SeqCst);
        let offset = slot * SLOT_SIZE;
        let mut end = 0;
        if !u.is_in {
            // SAFETY: `length` <= SLOT_SIZE, inside this slot of the registered buffer.
            unsafe {
                ptr::copy_nonoverlapping(u.data.as_ptr(), s.memory.buffer.add(offset), length)
            };
        }
        // The service's own silence completes towards nobody, so it never waits for a frame.
        if !u.is_in && !u.internal {
            let (frame, not_time) = st.clock.frame_for(u.start_frame, now_frame());
            if not_time {
                log::warn!(
                    "usb: iso pipe 0x{:02X}: start frame {} is not system time ({} ms): URBs complete back to back",
                    s.pipe,
                    u.start_frame,
                    now_frame()
                );
            }
            end = frame + u.packets as i64;
            st.clock.next_frame = end;
        }
        // Sparse OUT data (one SCO packet every few frames) starts each write at the next possible
        // frame; IN and continuous OUT join the previous transfer.
        let continue_stream = (u.is_in || s.continuous_out) && s.streaming.load(Ordering::SeqCst);
        let mut error = self.start(u, slot, offset, length, continue_stream);
        if error != 0 && continue_stream {
            // The stream ran dry (a gap): restart it at the next possible frame.
            error = self.start(u, slot, offset, length, false);
        }
        if error != 0 {
            log::warn!(
                "usb: iso 0x{:02X} submit failed, Win32 error {error}",
                s.pipe
            );
            s.streaming.store(false, Ordering::SeqCst);
            return Some(usbip::EPROTO);
        }
        s.streaming.store(true, Ordering::SeqCst);
        u.running.store(true, Ordering::SeqCst);
        // After close the transfer was aborted; nothing completes it here (the original threw).
        if let Some(pending) = &st.pending {
            let _ = pending.send((u.clone(), slot, end));
        }
        None
    }

    fn start(
        &self,
        u: &Urb,
        slot: usize,
        offset: usize,
        length: usize,
        continue_stream: bool,
    ) -> i32 {
        let s = &*self.shared;
        let ov = u.overlapped.load(Ordering::SeqCst);
        // SAFETY: the registration covers the whole buffer; this slot's descriptors and OVERLAPPED stay
        // valid until the transfer completes.
        let ok = unsafe {
            if u.is_in {
                WinUsb_ReadIsochPipeAsap(
                    s.memory.registration,
                    offset as u32,
                    length as u32,
                    i32::from(continue_stream),
                    u.packets as u32,
                    s.memory.descriptors.add(slot * MAX_PACKETS),
                    ov,
                )
            } else {
                WinUsb_WriteIsochPipeAsap(
                    s.memory.registration,
                    offset as u32,
                    length as u32,
                    i32::from(continue_stream),
                    ov,
                )
            }
        };
        let error = if ok != 0 { 0 } else { last_error() };
        if error == ERROR_IO_PENDING { 0 } else { error }
    }

    /// Cancels a URB in flight.
    pub(crate) fn cancel(&self, u: &Urb) {
        let ov = u.overlapped.load(Ordering::SeqCst);
        if u.running.load(Ordering::SeqCst) && !ov.is_null() {
            // SAFETY: `ov` is one of this pipe's OVERLAPPEDs on the device's file handle.
            unsafe { CancelIoEx(self.shared.device.file(), ov) };
        }
    }

    /// Aborts what is in flight, waits for the completions, then releases the buffer registration.
    pub(crate) fn close(&self) {
        let s = &*self.shared;
        s.closing.store(true, Ordering::SeqCst);
        WinUsbDevice::abort(s.iface, s.pipe);
        self.submit.lock().unwrap().pending = None;
        // Else (the completer did not end within 2 s) the memory stays allocated: WinUSB may still write into it.
        if let Some((thread, finished)) = self.completer.lock().unwrap().take()
            && matches!(
                finished.recv_timeout(Duration::from_millis(2000)),
                Err(RecvTimeoutError::Disconnected)
            )
        {
            let _ = thread.join();
            // SAFETY: the completer saw every transfer complete, so WinUSB no longer uses the buffer.
            unsafe { WinUsb_UnregisterIsochBuffer(s.memory.registration) };
            // SAFETY: no transfer is in flight and the completer has ended; the completer handle was
            // taken, so this runs once, and nothing touches the memory after close.
            unsafe { s.memory.free() };
        }
        log::info!(
            "usb: iso pipe 0x{:02X} closed: {} URBs ok, {} failed",
            s.pipe,
            s.urbs.load(Ordering::SeqCst),
            s.failed.load(Ordering::SeqCst)
        );
    }
}

/// Waits until `frame`; cut short while closing.
fn wait_for_frame(s: &IsoShared, frame: i64) {
    while !s.closing.load(Ordering::SeqCst) {
        let ms = frame - now_frame();
        if ms <= 0 {
            return;
        }
        thread::sleep(Duration::from_millis(ms.min(50) as u64));
    }
}

fn complete(s: &IsoShared, pending: Receiver<Pending>) {
    for (u, slot, end) in pending {
        let mut got = 0u32;
        // SAFETY: the OVERLAPPED belongs to a transfer started on this interface; waits for it.
        let ok = unsafe {
            WinUsb_GetOverlappedResult(s.iface.0, u.overlapped.load(Ordering::SeqCst), &mut got, 1)
        } != 0;
        let error = if ok { 0 } else { last_error() };
        u.running.store(false, Ordering::SeqCst);
        if !ok {
            if error != WinUsbDevice::ERROR_ABORTED && s.failed.fetch_add(1, Ordering::SeqCst) < 3 {
                log::warn!(
                    "usb: iso 0x{:02X} transfer failed, Win32 error {error}",
                    s.pipe
                );
            }
            s.streaming.store(false, Ordering::SeqCst);
            let status = if error == WinUsbDevice::ERROR_ABORTED {
                usbip::ECONNRESET
            } else {
                usbip::EPROTO
            };
            (s.done)(u, status, None);
            continue;
        }
        s.urbs.fetch_add(1, Ordering::SeqCst);
        if !u.is_in {
            wait_for_frame(s, end);
            let result = if u.internal {
                None
            } else {
                Some(out_result(&u))
            };
            (s.done)(u, 0, result);
            continue;
        }
        let n = u.packets;
        let mut data = vec![0u8; n * s.bytes_per_interval];
        // SAFETY: the transfer into this slot completed; `data.len()` <= SLOT_SIZE (checked at submit), and
        // the slot's first `n` descriptors were filled by WinUSB.
        let descriptors = unsafe {
            ptr::copy_nonoverlapping(
                s.memory.buffer.add(slot * SLOT_SIZE),
                data.as_mut_ptr(),
                data.len(),
            );
            std::slice::from_raw_parts(s.memory.descriptors.add(slot * MAX_PACKETS), n)
        };
        let result = in_result(data, descriptors);
        (s.done)(u, 0, Some(result));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lost_errors() {
        for e in [2, 6, 22, 433, 1167] {
            assert!(WinUsbDevice::is_device_lost(e));
        }
        for e in [0, 31, 121, 995] {
            assert!(!WinUsbDevice::is_device_lost(e));
        }
    }

    #[test]
    fn control_target() {
        // GET_INTERFACE (recipient interface) for interface 1 of 2.
        let setup = u64::from_le_bytes([0x81, 0x0A, 0, 0, 1, 0, 1, 0]);
        assert_eq!(control_interface_index(setup, 2), 1);
        // Interface 2 of 2 does not exist: the first one carries it.
        let setup = u64::from_le_bytes([0x81, 0x0A, 0, 0, 2, 0, 1, 0]);
        assert_eq!(control_interface_index(setup, 2), 0);
        // Device recipient (HCI command, class request to interface 0 goes as recipient device on some).
        let setup = u64::from_le_bytes([0x20, 0x00, 0, 0, 1, 0, 3, 0]);
        assert_eq!(control_interface_index(setup, 2), 0);
        // Class request to an interface (0x21).
        let setup = u64::from_le_bytes([0x21, 0x00, 0, 0, 1, 0, 3, 0]);
        assert_eq!(control_interface_index(setup, 2), 1);
    }

    #[test]
    fn usb_version_clamped() {
        let mut d = [0u8; 18];
        d[2..4].copy_from_slice(&0x0250u16.to_le_bytes());
        clamp_usb_version(&mut d);
        assert_eq!(&d[2..4], &[0x00, 0x02]);
        d[2..4].copy_from_slice(&0x0110u16.to_le_bytes());
        clamp_usb_version(&mut d);
        assert_eq!(&d[2..4], &[0x10, 0x01]);
    }

    fn interface(number: u8, alt: u8, endpoints: u8, class: u8) -> Vec<u8> {
        vec![9, 4, number, alt, endpoints, class, 1, 1, 0]
    }
    fn endpoint(address: u8, attributes: u8, size: u16) -> Vec<u8> {
        let s = size.to_le_bytes();
        vec![7, 5, address, attributes, s[0], s[1], 1]
    }

    /// A combined device: Wi-Fi-like interface 0, Bluetooth interfaces 1 (alt 0) and 2 (alts 0, 1) behind an IAD.
    fn combined_config() -> Vec<u8> {
        let mut c = vec![9, 2, 0, 0, 3, 1, 0, 0xE0, 50];
        c.extend(interface(0, 0, 1, 0xFF));
        c.extend(endpoint(0x84, 2, 512));
        c.extend([8, 0x0B, 1, 2, 0xE0, 1, 1, 0]);
        c.extend(interface(1, 0, 3, 0xE0));
        c.extend(endpoint(0x81, 3, 16));
        c.extend(endpoint(0x82, 2, 64));
        c.extend(endpoint(0x02, 2, 64));
        c.extend(interface(2, 0, 2, 0xE0));
        c.extend(endpoint(0x83, 1, 0));
        c.extend(endpoint(0x03, 1, 0));
        c.extend(interface(2, 1, 2, 0xE0));
        c.extend(endpoint(0x83, 1, 9));
        c.extend(endpoint(0x03, 1, 9));
        let total = c.len() as u16;
        c[2..4].copy_from_slice(&total.to_le_bytes());
        c
    }

    #[test]
    fn function_with_two_interfaces_is_composite() {
        let c = combined_config();
        let mut device = [0u8; 18];
        device[4] = 0xEF;
        device[17] = 3;
        let o = function_descriptors(&mut device, &c, &[1, 2]);
        let mut expected = vec![9, 2, 0, 0, 2, 1, 0, 0xC0, 50];
        expected.extend([8, 0x0B, 0, 2, 0xE0, 0x01, 0x01, 0]);
        expected.extend(interface(0, 0, 3, 0xE0));
        expected.extend(endpoint(0x81, 3, 16));
        expected.extend(endpoint(0x82, 2, 64));
        expected.extend(endpoint(0x02, 2, 64));
        expected.extend(interface(1, 0, 2, 0xE0));
        expected.extend(endpoint(0x83, 1, 0));
        expected.extend(endpoint(0x03, 1, 0));
        expected.extend(interface(1, 1, 2, 0xE0));
        expected.extend(endpoint(0x83, 1, 9));
        expected.extend(endpoint(0x03, 1, 9));
        let total = expected.len() as u16;
        expected[2..4].copy_from_slice(&total.to_le_bytes());
        assert_eq!(o, expected);
        assert_eq!(&device[4..7], &[0xEF, 0x02, 0x01]);
        assert_eq!(device[17], 1);
    }

    #[test]
    fn function_with_one_interface_is_plain_bluetooth() {
        let c = combined_config();
        let mut device = [0u8; 18];
        let o = function_descriptors(&mut device, &c, &[2]);
        let mut expected = vec![9, 2, 0, 0, 1, 1, 0, 0xC0, 50];
        expected.extend(interface(0, 0, 2, 0xE0));
        expected.extend(endpoint(0x83, 1, 0));
        expected.extend(endpoint(0x03, 1, 0));
        expected.extend(interface(0, 1, 2, 0xE0));
        expected.extend(endpoint(0x83, 1, 9));
        expected.extend(endpoint(0x03, 1, 9));
        let total = expected.len() as u16;
        expected[2..4].copy_from_slice(&total.to_le_bytes());
        assert_eq!(o, expected);
        assert_eq!(&device[4..7], &[0xE0, 0x01, 0x01]);
    }

    #[test]
    fn frame_clock_follows_system_time_frames() {
        let mut clock = FrameClock::default();
        // Asked frame close to now: frame numbers are system time, used as asked.
        assert_eq!(clock.frame_for(10_005, 10_000), (10_005, false));
        assert_eq!(clock.time_frames, Some(true));
        assert_eq!(clock.frame_for(9_990, 10_000), (9_990, false));
        // Wrap-around: the nearest 32-bit frame to now.
        let now = (1i64 << 32) + 5;
        assert_eq!(clock.frame_for(0xFFFF_FFFE, now), ((1i64 << 32) - 2, false));
        // Asked 0 (ASAP): after the previous URB, never before now.
        clock.next_frame = 20_000;
        assert_eq!(clock.frame_for(0, 10_000), (20_000, false));
        assert_eq!(clock.frame_for(0, 30_000), (30_001, false));
    }

    #[test]
    fn frame_clock_falls_back_back_to_back() {
        let mut clock = FrameClock::default();
        // The first OUT URB with frame 0 decides nothing.
        assert_eq!(clock.frame_for(0, 5_000), (5_001, false));
        assert_eq!(clock.time_frames, None);
        // Far from now: not system time, flagged once.
        assert_eq!(clock.frame_for(100, 50_000), (50_001, true));
        assert_eq!(clock.time_frames, Some(false));
        clock.next_frame = 50_004;
        assert_eq!(clock.frame_for(100, 50_001), (50_004, false));
        // Exactly at the tolerance still counts as system time.
        let mut edge = FrameClock::default();
        assert_eq!(edge.frame_for(11_000, 10_000), (11_000, false));
        assert_eq!(edge.time_frames, Some(true));
        let mut beyond = FrameClock::default();
        assert!(beyond.frame_for(11_001, 10_000).1);
    }

    #[test]
    fn out_result_counts_every_packet() {
        let mut d = vec![0u8; 48];
        for (i, l) in [60u32, 0, 24].iter().enumerate() {
            usbip::put_u32(&mut d, 16 * i, 60 * i as u32);
            usbip::put_u32(&mut d, 16 * i + 4, *l);
        }
        let u = Urb {
            packets: 3,
            iso_descriptors: Some(d),
            ..Default::default()
        };
        assert_eq!(
            out_result(&u),
            IsoResult {
                data: vec![],
                offsets: vec![0, 0, 0],
                actual: vec![60, 0, 24],
                status: vec![0, 0, 0]
            }
        );
    }

    #[test]
    fn in_result_from_controller_descriptors() {
        let descriptors = [
            USBD_ISO_PACKET_DESCRIPTOR {
                Offset: 0,
                Length: 9,
                Status: 0,
            },
            USBD_ISO_PACKET_DESCRIPTOR {
                Offset: 9,
                Length: 0,
                Status: -1,
            },
        ];
        let r = in_result(vec![1; 18], &descriptors);
        assert_eq!(r.offsets, vec![0, 9]);
        assert_eq!(r.actual, vec![9, 0]);
        assert_eq!(r.status, vec![0, -1]);
        assert_eq!(r.data.len(), 18);
    }

    #[test]
    fn iso_sizes() {
        // IN reads packets * bytes per interval; OUT writes its data.
        let input = Urb {
            is_in: true,
            packets: 6,
            ..Default::default()
        };
        assert_eq!(transfer_length(&input, 49), 294);
        let output = Urb {
            data: vec![0; 60],
            packets: 3,
            ..Default::default()
        };
        assert_eq!(transfer_length(&output, 49), 60);
        // The largest IN URB that fits a slot at 63 bytes per interval.
        let big = Urb {
            is_in: true,
            packets: 65,
            ..Default::default()
        };
        assert!(transfer_length(&big, 63) <= SLOT_SIZE);
        let too_big = Urb {
            is_in: true,
            packets: 66,
            ..Default::default()
        };
        assert!(transfer_length(&too_big, 63) > SLOT_SIZE);
        assert_eq!(std::mem::size_of::<USBD_ISO_PACKET_DESCRIPTOR>(), 12);
        assert_eq!(std::mem::size_of::<WINUSB_PIPE_INFORMATION>(), 12);
        assert_eq!(std::mem::size_of::<USB_INTERFACE_DESCRIPTOR>(), 9);
        assert_eq!(std::mem::size_of::<WINUSB_SETUP_PACKET>(), 8);
        assert_eq!(std::mem::size_of::<OVERLAPPED>(), 32);
    }

    #[test]
    fn hex_like_dotnet() {
        assert_eq!(hex(&[0x0A, 0xFF, 0x00]), "0AFF00");
    }

    #[test]
    fn frames_are_milliseconds_since_boot() {
        let a = now_frame();
        thread::sleep(Duration::from_millis(20));
        let b = now_frame();
        assert!(b - a >= 15 && b - a < 1000, "{a} -> {b}");
    }
}
