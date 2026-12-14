//! Changes of Windows' default sound output (`DefaultOutputWatcher.cs`). Windows raises one
//! callback per role for each change, on an audio service thread; this only flags it, and one
//! worker thread runs `on_change` once, 250 ms later, for every burst.

use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole,
    eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{PCWSTR, Result, implement};

use crate::com;

const COALESCE: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Flags {
    pending: bool,
    running: bool,
    stopped: bool,
}

struct Shared {
    flags: Mutex<Flags>,
    on_change: Box<dyn Fn() + Send + Sync>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl Shared {
    fn flag(self: &Arc<Self>) {
        {
            let mut f = lock(&self.flags);
            if f.stopped {
                return;
            }
            f.pending = true;
            if f.running {
                return;
            }
            f.running = true;
        }
        let s = self.clone();
        thread::spawn(move || s.run());
    }

    fn run(&self) {
        thread::sleep(COALESCE);
        loop {
            {
                let mut f = lock(&self.flags);
                if !f.pending || f.stopped {
                    f.running = false;
                    return;
                }
                f.pending = false;
            }
            (self.on_change)();
        }
    }
}

#[implement(IMMNotificationClient)]
struct Client(Arc<Shared>);

impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> { Ok(()) }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> { Ok(()) }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> { Ok(()) }

    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        if flow == eRender && (role == eConsole || role == eMultimedia) {
            self.0.flag();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> { Ok(()) }
}

/// Registered until dropped.
pub struct DefaultOutputWatcher {
    shared: Arc<Shared>,
    registered: Option<(IMMDeviceEnumerator, IMMNotificationClient)>,
}

// SAFETY: the enumerator and the client are free-threaded COM objects (MMDevice is both-threaded).
unsafe impl Send for DefaultOutputWatcher {}
unsafe impl Sync for DefaultOutputWatcher {}

impl DefaultOutputWatcher {
    /// `on_change` runs on a worker thread after each burst of default-output changes. Without
    /// Core Audio nothing is followed (logged).
    pub fn start(on_change: impl Fn() + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared { flags: Mutex::default(), on_change: Box::new(on_change) });
        let registered = (|| -> Result<_> {
            com::ensure_mta()?;
            // SAFETY: plain COM activation and registration; the client lives as long as the registration.
            unsafe {
                let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let client: IMMNotificationClient = Client(shared.clone()).into();
                devices.RegisterEndpointNotificationCallback(&client)?;
                Ok((devices, client))
            }
        })();
        match &registered {
            Ok(_) => log::info!("follow: following the default output"),
            Err(e) => log::warn!("follow: default output not followed: {e}"),
        }
        Self { shared, registered: registered.ok() }
    }
}

impl Drop for DefaultOutputWatcher {
    fn drop(&mut self) {
        lock(&self.shared.flags).stopped = true;
        if let Some((devices, client)) = self.registered.take() {
            // SAFETY: unregisters the client registered in `start`.
            let r = unsafe { devices.UnregisterEndpointNotificationCallback(&client) };
            log::info!("follow: stopped ({r:?})");
        }
    }
}
