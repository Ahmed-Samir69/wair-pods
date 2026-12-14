//! The settings store shared by the app's threads (`SettingsStore.cs`): every change is saved at
//! once, and only when it changes something.

use std::io;
use std::sync::{Mutex, MutexGuard};

use crate::session::Persist;
use crate::settings::{
    Capabilities, DeviceModel, HostSettings, MicSide, PodSettings, ProximityKeys, SettingsStore, StemModes, pairing_date_text,
    parse_pairing_date,
};

type Protect = Box<dyn Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync>;

pub struct Profile {
    store: Mutex<SettingsStore>,
    /// Encrypts keys.bin (DPAPI on Windows).
    protect: Protect,
}

impl Profile {
    pub fn new(store: SettingsStore, protect: impl Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync + 'static) -> Self {
        Self { store: Mutex::new(store), protect: Box::new(protect) }
    }

    /// The store, locked: keep the guard short.
    pub fn lock(&self) -> MutexGuard<'_, SettingsStore> { self.store.lock().unwrap_or_else(|e| e.into_inner()) }

    /// Applies `f`; when it reports a change, saves settings.json. The change stays in memory even
    /// when saving fails, and is written with the next save.
    pub fn update(&self, f: impl FnOnce(&mut SettingsStore) -> bool) -> io::Result<bool> {
        let mut s = self.lock();
        if !f(&mut s) {
            return Ok(false);
        }
        s.save()?;
        Ok(true)
    }

    pub fn last_used(&self) -> Option<u64> { self.lock().settings.last_used }

    pub fn set_last_used(&self, address: u64) -> io::Result<bool> {
        self.update(|s| s.settings.last_used.replace(address) != Some(address))
    }

    pub fn model(&self, address: u64) -> Option<DeviceModel> { self.lock().settings.models.get(&address).cloned() }

    pub fn set_model(&self, address: u64, model: DeviceModel) -> io::Result<bool> {
        self.update(|s| s.settings.models.insert(address, model.clone()).as_ref() != Some(&model))
    }

    pub fn has_keys(&self, address: u64) -> bool { self.lock().keys.contains_key(&address) }

    pub fn keys(&self, address: u64) -> Option<ProximityKeys> { self.lock().keys.get(&address).cloned() }

    pub fn host_settings(&self, address: u64) -> HostSettings { self.lock().settings.devices.get(&address).cloned().unwrap_or_default() }

    /// True when the settings differ from the stored ones (then stored even if saving fails).
    pub fn set_host_settings(&self, address: u64, settings: HostSettings) -> io::Result<bool> {
        self.update(|s| s.settings.devices.insert(address, settings.clone()).as_ref() != Some(&settings))
    }

    /// Like [`Profile::set_host_settings`], only for a pair without saved settings.
    pub fn set_host_settings_if_missing(&self, address: u64, settings: HostSettings) -> io::Result<bool> {
        self.update(|s| match s.settings.devices.entry(address) {
            std::collections::btree_map::Entry::Occupied(_) => false,
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(settings);
                true
            }
        })
    }

    /// Records the install date (a FILETIME) of the pair's Windows entry. A new date whose old
    /// entry is gone (`entry_exists` false) means the pair was paired again: its remembered
    /// capabilities and pod settings are cleared and true is returned. A new date whose old entry
    /// still exists belongs to another radio and is only stored.
    pub fn set_pairing_date(&self, address: u64, date: u64, entry_exists: impl FnOnce(u64) -> bool) -> io::Result<bool> {
        let mut repaired = false;
        self.update(|s| {
            let stored = s.settings.pairing_dates.get(&address).and_then(|t| parse_pairing_date(t));
            if stored == Some(date) {
                return false;
            }
            repaired = stored.is_some_and(|d| !entry_exists(d));
            s.settings.pairing_dates.insert(address, pairing_date_text(date));
            if repaired {
                s.settings.capabilities.remove(&address);
                s.settings.pod_settings.remove(&address);
            }
            log::info!(
                "{}: {}",
                crate::mac::format(address),
                match (stored, repaired) {
                    (_, true) => "paired again; remembered capabilities and pod settings cleared",
                    (Some(_), false) => "entry on another radio, pairing date replaced",
                    (None, _) => "pairing date stored",
                }
            );
            true
        })?;
        Ok(repaired)
    }
}

impl Persist for Profile {
    fn capabilities(&self, a: u64) -> Capabilities { self.lock().settings.capabilities.get(&a).copied().unwrap_or_default() }
    fn pod_settings(&self, a: u64) -> PodSettings { self.lock().settings.pod_settings.get(&a).cloned().unwrap_or_default() }
    fn model_number(&self, a: u64) -> Option<String> { self.model(a).map(|m| m.number) }
    fn ear_detection(&self, a: u64) -> bool { self.lock().settings.ear_detection.get(&a).copied().unwrap_or(true) }
    fn mic_side(&self, a: u64) -> MicSide { self.lock().settings.mic_side.get(&a).copied().unwrap_or_default() }
    fn allow_off(&self, a: u64) -> bool { self.lock().settings.allow_off.get(&a).copied().unwrap_or(false) }
    fn stem_modes(&self, a: u64) -> StemModes { self.lock().settings.stem_modes.get(&a).copied().unwrap_or(StemModes::DEFAULT) }
    fn heart_rate(&self, a: u64) -> bool { self.lock().settings.heart_rate.get(&a).copied().unwrap_or(false) }

    fn set_heart_rate(&self, a: u64, on: bool) -> io::Result<()> { self.update(|s| s.settings.heart_rate.insert(a, on) != Some(on)).map(drop) }

    fn set_ear_detection(&self, a: u64, on: bool) -> io::Result<()> {
        self.update(|s| s.settings.ear_detection.insert(a, on) != Some(on)).map(drop)
    }

    fn set_mic_side(&self, a: u64, side: MicSide) -> io::Result<()> {
        self.update(|s| s.settings.mic_side.insert(a, side) != Some(side)).map(drop)
    }

    fn set_allow_off(&self, a: u64, on: bool) -> io::Result<()> { self.update(|s| s.settings.allow_off.insert(a, on) != Some(on)).map(drop) }

    fn set_stem_modes(&self, a: u64, modes: StemModes) -> io::Result<()> {
        self.update(|s| s.settings.stem_modes.insert(a, modes) != Some(modes)).map(drop)
    }

    fn set_pod_settings(&self, a: u64, settings: PodSettings) -> io::Result<()> {
        self.update(|s| s.settings.pod_settings.insert(a, settings.clone()).as_ref() != Some(&settings)).map(drop)
    }

    fn set_capabilities(&self, a: u64, capabilities: Capabilities) -> io::Result<()> {
        self.update(|s| s.settings.capabilities.insert(a, capabilities) != Some(capabilities)).map(drop)
    }

    fn set_keys(&self, a: u64, keys: ProximityKeys) -> io::Result<bool> {
        let mut s = self.lock();
        if s.keys.get(&a) == Some(&keys) {
            return Ok(false);
        }
        s.keys.insert(a, keys);
        s.save_keys(&self.protect)?;
        log::info!("proximity keys stored for {}", crate::mac::format(a));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> (Profile, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("wair-profile-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        (Profile::new(SettingsStore::open(&dir, None, |_| None), |p: &[u8]| Some(p.to_vec())), dir)
    }

    #[test]
    fn saves_only_changes() {
        let (p, dir) = profile();
        assert!(p.set_last_used(0xA1).unwrap());
        assert!(!p.set_last_used(0xA1).unwrap());
        p.set_ear_detection(0xA1, false).unwrap();
        assert!(!p.ear_detection(0xA1));
        assert!(p.ear_detection(0xB2));
        assert!(p.set_host_settings_if_missing(0xA1, HostSettings { hd_voice: true, ..HostSettings::default() }).unwrap());
        assert!(!p.set_host_settings_if_missing(0xA1, HostSettings::default()).unwrap());
        assert!(p.host_settings(0xA1).hd_voice);
        let keys = ProximityKeys { irk: [1; 16], enc_key: [2; 16] };
        assert!(p.set_keys(0xA1, keys.clone()).unwrap());
        assert!(!p.set_keys(0xA1, keys).unwrap());
        // A fresh store reads what was saved.
        let again = SettingsStore::open(&dir, None, |b| Some(b.to_vec()));
        assert_eq!(again.settings.last_used, Some(0xA1));
        assert_eq!(again.settings.ear_detection.get(&0xA1), Some(&false));
        assert!(again.keys.contains_key(&0xA1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_pairing_clears_what_was_remembered() {
        let (p, dir) = profile();
        p.set_capabilities(0xA1, Capabilities(Capabilities::ADAPTIVE)).unwrap();
        p.set_pod_settings(0xA1, PodSettings { tone_volume: Some(50), ..PodSettings::default() }).unwrap();
        // First date: stored only.
        assert!(!p.set_pairing_date(0xA1, 1000, |_| unreachable!()).unwrap());
        // Same date: nothing.
        assert!(!p.set_pairing_date(0xA1, 1000, |_| unreachable!()).unwrap());
        // Another radio's entry, the old one still there: stored only.
        assert!(!p.set_pairing_date(0xA1, 2000, |old| old == 1000).unwrap());
        assert_eq!(p.capabilities(0xA1), Capabilities(Capabilities::ADAPTIVE));
        // The old entry is gone: paired again.
        assert!(p.set_pairing_date(0xA1, 3000, |_| false).unwrap());
        assert_eq!(p.capabilities(0xA1), Capabilities(0));
        assert_eq!(p.pod_settings(0xA1), PodSettings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
