//! Windows as the connection manager sees it.

use std::io;
use std::sync::Arc;

use wair_core::connection::{LinkDevice, Platform};
use wair_core::session::Transport;

use crate::link::{BluetoothLink, LinkEvent};
use crate::{aap, audio, bluetooth};

/// ERROR_GEN_FAILURE, for a pipe error without a Win32 code.
const ERROR_GEN_FAILURE: u32 = 31;

pub struct WinPlatform {
    link: BluetoothLink,
}

impl WinPlatform {
    /// Starts watching the paired pairs; `listener` gets their link changes (hand them to
    /// `ConnectionManager::link_changed` and `link_devices_changed`).
    pub fn start(listener: impl Fn(LinkEvent) + Send + Sync + 'static) -> Self { Self { link: BluetoothLink::start(listener) } }

    pub fn link(&self) -> &BluetoothLink { &self.link }
}

impl Platform for WinPlatform {
    fn devices(&self) -> Vec<LinkDevice> { self.link.snapshot() }
    fn is_up(&self, address: u64) -> bool { self.link.is_up(address) }
    fn is_listed(&self, address: u64) -> bool { self.link.is_listed(address) }
    fn product_id(&self, address: u64) -> u16 { self.link.product_id(address) }
    fn recheck(&self, address: u64) { self.link.recheck(address) }

    fn open_aap(&self, address: u64) -> Result<Arc<dyn Transport>, u32> {
        match aap::open(address) {
            Ok(pipe) => Ok(Arc::new(pipe)),
            Err(e) => Err(e.raw_os_error().map_or(ERROR_GEN_FAILURE, |c| c as u32)),
        }
    }

    fn is_default_output(&self, address: u64) -> Option<bool> { audio::is_default_output(address).ok() }

    fn disconnect_audio(&self, address: u64) -> io::Result<()> { audio::disconnect(address) }

    fn set_hands_free(&self, address: u64, enabled: bool, changing: &mut dyn FnMut()) -> io::Result<()> {
        bluetooth::set_hands_free(address, enabled, changing)
    }

    fn hands_free_enabled(&self, address: u64) -> bool { bluetooth::hands_free_on(address) }

    fn install_date(&self, address: u64) -> Option<u64> { bluetooth::install_date(address) }
    fn has_entry_dated(&self, address: u64, date: u64) -> bool { bluetooth::has_entry_dated(address, date) }
}
