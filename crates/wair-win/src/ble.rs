//! Passive BLE scan for Apple proximity adverts (the helper DLL's `wpn_ble_start`): every
//! manufacturer payload of company 0x004C that starts with type 0x07, after the company ID.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher, BluetoothLEManufacturerData, BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::BluetoothAddressType;
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter};
use windows::core::Result;

use crate::com;

const APPLE: u16 = 0x004C;
const PROXIMITY_PAIRING: u8 = 0x07;

/// (address, address type 0 public / 1 random, RSSI, payload after the company ID).
pub type Callback = dyn Fn(u64, u8, i16, &[u8]) + Send + Sync;
type Slot = Arc<RwLock<Option<Arc<Callback>>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

struct Running {
    watcher: BluetoothLEAdvertisementWatcher,
    token: i64,
    slot: Slot,
}

impl Running {
    fn start(callback: Arc<Callback>) -> Result<Self> {
        com::ensure_mta()?;
        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        watcher.SetScanningMode(BluetoothLEScanningMode::Passive)?;
        let prefix = DataWriter::new()?;
        prefix.WriteByte(PROXIMITY_PAIRING)?;
        let filter = BluetoothLEManufacturerData::new()?;
        filter.SetCompanyId(APPLE)?;
        filter.SetData(&prefix.DetachBuffer()?)?;
        watcher.AdvertisementFilter()?.Advertisement()?.ManufacturerData()?.Append(&filter)?;
        let slot: Slot = Arc::new(RwLock::new(Some(callback)));
        let s = slot.clone();
        let handler = TypedEventHandler::<BluetoothLEAdvertisementWatcher, BluetoothLEAdvertisementReceivedEventArgs>::new(move |_, args| {
            if let Ok(args) = args.ok() {
                // A panic must not unwind into Windows.
                if catch_unwind(AssertUnwindSafe(|| received(args, &s))).is_err() {
                    log::error!("advert handler failed");
                }
            }
            Ok(())
        });
        let token = watcher.Received(&handler)?;
        watcher.Start()?;
        Ok(Self { watcher, token, slot })
    }

    fn stop(self) {
        // Stopping a watcher that aborted (radio off) may fail; the callback is cleared regardless.
        let _ = self.watcher.RemoveReceived(self.token);
        let _ = self.watcher.Stop();
        // Waits for an advert being handled; any later one finds no callback.
        *self.slot.write().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

fn received(args: &BluetoothLEAdvertisementReceivedEventArgs, slot: &Slot) {
    let read = || -> Result<()> {
        let list = args.Advertisement()?.ManufacturerData()?;
        for i in 0..list.Size()? {
            let item = list.GetAt(i)?;
            if item.CompanyId()? != APPLE {
                continue;
            }
            let buffer = item.Data()?;
            let mut data = vec![0u8; buffer.Length()? as usize];
            DataReader::FromBuffer(&buffer)?.ReadBytes(&mut data)?;
            if data.first() != Some(&PROXIMITY_PAIRING) {
                continue;
            }
            let address = args.BluetoothAddress()?;
            let kind = u8::from(args.BluetoothAddressType()? == BluetoothAddressType::Random);
            let rssi = args.RawSignalStrengthInDBm()?;
            if let Some(callback) = slot.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
                callback(address, kind, rssi, &data);
            }
        }
        Ok(())
    };
    if let Err(e) = read() {
        log::debug!("advert not read: {e}");
    }
}

/// The scan; stopped on drop.
pub struct BleScanner {
    callback: Arc<Callback>,
    running: Mutex<Option<Running>>,
}

impl BleScanner {
    /// Starts scanning; a failed start (no radio) is logged, and [`Self::restart`] tries again.
    pub fn start(callback: impl Fn(u64, u8, i16, &[u8]) + Send + Sync + 'static) -> Self {
        let scanner = Self { callback: Arc::new(callback), running: Mutex::new(None) };
        scanner.restart();
        scanner
    }

    /// Stops and starts the watcher: it stops silently when it aborts (radio off). Call it when a
    /// radio arrives and when a link comes up (the radio is on then).
    pub fn restart(&self) -> bool {
        let mut running = lock(&self.running);
        if let Some(r) = running.take() {
            r.stop();
        }
        match Running::start(self.callback.clone()) {
            Ok(r) => {
                log::info!("BLE watcher started");
                *running = Some(r);
                true
            }
            Err(e) => {
                log::warn!("BLE watcher not started: {e}");
                false
            }
        }
    }

    pub fn stop(&self) {
        if let Some(r) = lock(&self.running).take() {
            r.stop();
            log::info!("BLE watcher stopped");
        }
    }
}

impl Drop for BleScanner {
    fn drop(&mut self) { self.stop() }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use super::*;

    /// Listens for 10 s and prints the proximity adverts heard (open an AirPods case nearby).
    /// `cargo test -p wair-win live_ble -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a Bluetooth radio"]
    fn live_ble_hears_proximity_adverts() {
        let heard = Arc::new(AtomicU32::new(0));
        let h = heard.clone();
        let scanner = BleScanner::start(move |address, kind, rssi, data| {
            h.fetch_add(1, Ordering::Relaxed);
            println!("{address:012X} type {kind} rssi {rssi} len {} model {:02X}{:02X}", data.len(), data.get(4).unwrap_or(&0), data.get(3).unwrap_or(&0));
        });
        std::thread::sleep(Duration::from_secs(10));
        drop(scanner);
        println!("{} adverts", heard.load(Ordering::Relaxed));
    }
}

