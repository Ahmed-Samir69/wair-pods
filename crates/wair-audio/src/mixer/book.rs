//! The Mixer page's bookkeeping (`Mixer.cs`): the endpoint list, picks and volumes in the
//! settings, which sources the engine plays, and when the mic pipeline must stream for WPods' mic.
//! Plain code over [`EngineOps`], [`MixerSettings`] and [`MicFeed`], so tests use fakes.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use wair_core::settings::MixerConfig;

use super::{MicFeed, MixerDevice, MixerSettings, MixerState};

/// A setting's volume when it has none.
pub(crate) const DEFAULT_VOLUME: i32 = 100;

/// What the bookkeeping asks of the engine.
pub(crate) trait EngineOps: Send + Sync {
    /// Adds a source or updates its gain (linear, 0..1).
    fn set_source(&self, id: &str, gain: f32) -> windows_core::Result<()>;
    fn remove_source(&self, id: &str);
    /// Plays to this pair (0 = none).
    fn set_target(&self, address: u64);
}

/// The volume of `id` (0..=100) in `config`.
pub(crate) fn volume(config: &MixerConfig, id: &str) -> i32 { config.volumes.get(id).copied().unwrap_or(DEFAULT_VOLUME) }

/// Squared: a roughly even loudness step across the slider (50% = -12 dB).
pub(crate) fn gain(percent: i32) -> f32 {
    let level = percent as f32 / 100.0;
    level * level
}

/// Inputs first, then outputs; in each, active endpoints first, then by name (ignoring case).
pub(crate) fn order(a: &MixerDevice, b: &MixerDevice) -> Ordering {
    if a.flow != b.flow {
        return (b.flow as i32).cmp(&(a.flow as i32));
    }
    let (aa, ba) = (a.state == MixerState::Active, b.state == MixerState::Active);
    if aa != ba {
        return if aa { Ordering::Less } else { Ordering::Greater };
    }
    a.name.to_lowercase().cmp(&b.name.to_lowercase())
}

pub(crate) struct Book {
    settings: Arc<dyn MixerSettings>,
    /// `None` when the engine is not available.
    engine: Option<Arc<dyn EngineOps>>,
    mic: Option<Arc<dyn MicFeed>>,
    devices: Arc<[MixerDevice]>,
    ids: HashSet<String>,
    own_mic_ids: HashSet<String>,
    pairs: HashSet<u64>,
    target: u64,
    disposed: bool,
}

impl Book {
    /// Starts playing the picked endpoints when the mixer is on.
    pub fn new(settings: Arc<dyn MixerSettings>, engine: Option<Arc<dyn EngineOps>>, mic: Option<Arc<dyn MicFeed>>) -> Self {
        let book = Self {
            settings,
            engine,
            mic,
            devices: Arc::from([]),
            ids: HashSet::new(),
            own_mic_ids: HashSet::new(),
            pairs: HashSet::new(),
            target: 0,
            disposed: false,
        };
        let config = book.settings.mixer();
        if config.enabled {
            for id in &config.sources {
                book.set_source(id, volume(&config, id));
            }
        }
        book
    }

    pub fn devices(&self) -> Arc<[MixerDevice]> { self.devices.clone() }

    pub fn disposed(&self) -> bool { self.disposed }

    /// The pairs the last list was made with.
    pub fn knows_pairs(&self, pairs: &[u64]) -> bool { pairs.iter().all(|p| self.pairs.contains(p)) }

    /// Picks or unpicks a listed endpoint; its volume is kept either way.
    pub fn set_picked(&mut self, id: &str, on: bool) {
        let config = self.settings.mixer();
        let picked = config.sources.iter().any(|s| s == id);
        if self.disposed || !self.ids.contains(id) || picked == on {
            return;
        }
        let mut sources = config.sources.clone();
        if on {
            sources.push(id.to_string());
            if config.enabled {
                self.set_source(id, volume(&config, id));
            }
        } else {
            sources.retain(|s| s != id);
            self.remove_source(id);
        }
        self.save(MixerConfig { sources, ..config });
        log::info!("mixer: {} {id}", if on { "picked" } else { "unpicked" });
        self.update_direct();
    }

    /// Sets a listed endpoint's volume (0..=100) at once; saved only when `save` (slider released).
    pub fn set_volume(&mut self, id: &str, percent: i32, save: bool) {
        let config = self.settings.mixer();
        if self.disposed || !self.ids.contains(id) {
            return;
        }
        if config.enabled && config.sources.iter().any(|s| s == id) {
            self.set_source(id, percent);
        }
        if save {
            let mut volumes = config.volumes.clone();
            volumes.insert(id.to_string(), percent);
            self.save(MixerConfig { volumes, ..config });
        }
    }

    /// Plays the picked endpoints or stops them all; the picks and volumes stay either way.
    pub fn set_enabled(&mut self, on: bool) {
        let config = self.settings.mixer();
        if self.disposed || config.enabled == on {
            return;
        }
        for id in &config.sources {
            if on {
                self.set_source(id, volume(&config, id));
            } else {
                self.remove_source(id);
            }
        }
        self.save(MixerConfig { enabled: on, ..config });
        log::info!("mixer: {}", if on { "turned on" } else { "turned off" });
        self.update_direct();
    }

    /// Plays to this pair (0 = none).
    pub fn set_target(&mut self, address: u64) {
        if self.disposed || self.target == address || self.engine.is_none() {
            return;
        }
        self.target = address;
        if let Some(e) = &self.engine {
            e.set_target(address);
        }
        log::info!("mixer: output {}", if address == 0 { "none".to_string() } else { wair_core::mac::format(address) });
        self.update_direct();
    }

    pub fn detached(&mut self, address: u64) {
        if self.target == address {
            self.set_target(0);
        }
    }

    /// A fresh endpoint list (`pairs`: the pairs it was made with); false when disposed. Sorts it,
    /// lists not-present endpoints only when picked, and forgets endpoints Windows no longer knows.
    pub fn apply_list(&mut self, mut found: Vec<MixerDevice>, pairs: HashSet<u64>) -> bool {
        found.sort_by(order);
        let ids: HashSet<String> = found.iter().map(|d| d.id.clone()).collect();
        let own_mic_ids = found.iter().filter(|d| d.own_mic && d.state != MixerState::NotPresent).map(|d| d.id.clone()).collect();
        // Not-present endpoints (unplugged or removed hardware, old jacks) stay known, so a pick
        // survives until the device is back, but are listed only when picked: like the Sound
        // control panel, which never shows them.
        let picked = self.settings.mixer().sources;
        found.retain(|d| d.state != MixerState::NotPresent || picked.contains(&d.id));
        if self.disposed {
            return false;
        }
        self.devices = found.into();
        self.ids = ids;
        self.own_mic_ids = own_mic_ids;
        self.pairs = pairs;
        self.forget_gone();
        self.update_direct();
        true
    }

    /// Stops everything; later calls do nothing.
    pub fn dispose(&mut self) {
        self.disposed = true;
        if let Some(mic) = &self.mic {
            mic.set_direct_listener(false);
        }
    }

    /// Endpoints Windows no longer knows in any state are gone for good: drop their pick and volume.
    fn forget_gone(&mut self) {
        let config = self.settings.mixer();
        let mut sources = config.sources.clone();
        let mut volumes = config.volumes.clone();
        for id in &config.sources {
            if !self.ids.contains(id) {
                sources.retain(|s| s != id);
                self.remove_source(id);
                log::info!("mixer: forgot {id}: no longer in Windows");
            }
        }
        volumes.retain(|id, _| self.ids.contains(id));
        if sources.len() != config.sources.len() || volumes.len() != config.volumes.len() {
            self.save(MixerConfig { sources, volumes, ..config });
        }
    }

    /// The mic pipeline streams the AirPods mic while the mixer plays WPods' mic (on, picked, with
    /// a pair attached).
    fn update_direct(&self) {
        let Some(mic) = &self.mic else { return };
        let config = self.settings.mixer();
        let wanted =
            !self.disposed && self.target != 0 && config.enabled && config.sources.iter().any(|s| self.own_mic_ids.contains(s));
        mic.set_direct_listener(wanted);
    }

    fn set_source(&self, id: &str, percent: i32) {
        let Some(e) = &self.engine else { return };
        if let Err(err) = e.set_source(id, gain(percent)) {
            log::warn!("mixer: source {id} not set: {err}");
        }
    }

    fn remove_source(&self, id: &str) {
        if let Some(e) = &self.engine {
            e.remove_source(id);
        }
    }

    fn save(&self, config: MixerConfig) {
        // Kept for this session; the next successful save writes it.
        if let Err(e) = self.settings.set_mixer(config) {
            log::warn!("mixer: settings not saved: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::mixer::MixerFlow;

    #[derive(Default)]
    struct FakeEngine {
        sources: Mutex<BTreeMap<String, f32>>,
        target: Mutex<u64>,
    }

    impl EngineOps for FakeEngine {
        fn set_source(&self, id: &str, gain: f32) -> windows_core::Result<()> {
            self.sources.lock().unwrap().insert(id.into(), gain);
            Ok(())
        }
        fn remove_source(&self, id: &str) { self.sources.lock().unwrap().remove(id); }
        fn set_target(&self, address: u64) { *self.target.lock().unwrap() = address; }
    }

    struct FakeSettings {
        config: Mutex<MixerConfig>,
        saves: Mutex<u32>,
        fail: bool,
    }

    impl MixerSettings for FakeSettings {
        fn mixer(&self) -> MixerConfig { self.config.lock().unwrap().clone() }
        fn set_mixer(&self, config: MixerConfig) -> io::Result<()> {
            *self.config.lock().unwrap() = config;
            *self.saves.lock().unwrap() += 1;
            if self.fail { Err(io::Error::other("read-only")) } else { Ok(()) }
        }
    }

    #[derive(Default)]
    struct FakeMic(Mutex<Vec<bool>>);

    impl MicFeed for FakeMic {
        fn set_direct_listener(&self, on: bool) { self.0.lock().unwrap().push(on); }
        fn open_direct(&self) {}
        fn close_direct(&self) {}
        fn pull(&self, _: &mut [f32]) {}
    }

    impl FakeMic {
        fn last(&self) -> Option<bool> { self.0.lock().unwrap().last().copied() }
    }

    fn device(id: &str, name: &str, flow: MixerFlow, state: MixerState) -> MixerDevice {
        MixerDevice { id: id.into(), name: name.into(), flow, state, pair: 0, own_mic: false }
    }

    struct Setup {
        book: Book,
        engine: Arc<FakeEngine>,
        settings: Arc<FakeSettings>,
        mic: Arc<FakeMic>,
    }

    fn setup(config: MixerConfig) -> Setup {
        let engine = Arc::new(FakeEngine::default());
        let settings = Arc::new(FakeSettings { config: Mutex::new(config), saves: Mutex::new(0), fail: false });
        let mic = Arc::new(FakeMic::default());
        let book = Book::new(settings.clone(), Some(engine.clone()), Some(mic.clone()));
        Setup { book, engine, settings, mic }
    }

    fn config(sources: &[&str], volumes: &[(&str, i32)], enabled: bool) -> MixerConfig {
        MixerConfig {
            sources: sources.iter().map(|s| s.to_string()).collect(),
            volumes: volumes.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            enabled,
        }
    }

    fn list() -> Vec<MixerDevice> {
        let mut own = device("own", "WPods Mic", MixerFlow::Input, MixerState::Active);
        own.own_mic = true;
        vec![
            device("spk", "Speakers", MixerFlow::Output, MixerState::Active),
            device("old", "Old jack", MixerFlow::Output, MixerState::NotPresent),
            device("mic", "microphone", MixerFlow::Input, MixerState::Unplugged),
            device("cam", "Camera mic", MixerFlow::Input, MixerState::Active),
            own,
        ]
    }

    #[test]
    fn volumes_are_squared_gains() {
        assert_eq!(gain(100), 1.0);
        assert_eq!(gain(50), 0.25);
        assert_eq!(gain(0), 0.0);
        assert!((20.0 * gain(50).log10() + 12.04).abs() < 0.01);
        assert_eq!(volume(&config(&[], &[("a", 30)], true), "a"), 30);
        assert_eq!(volume(&config(&[], &[], true), "a"), DEFAULT_VOLUME);
    }

    #[test]
    fn the_picked_sources_play_from_the_start_when_on() {
        let s = setup(config(&["spk", "cam"], &[("spk", 50)], true));
        assert_eq!(*s.engine.sources.lock().unwrap(), BTreeMap::from([("cam".into(), 1.0), ("spk".into(), 0.25)]));
        let s = setup(config(&["spk"], &[], false));
        assert!(s.engine.sources.lock().unwrap().is_empty());
    }

    #[test]
    fn the_list_is_sorted_and_hides_unpicked_not_present_endpoints() {
        let mut s = setup(config(&[], &[], true));
        assert!(s.book.apply_list(list(), HashSet::new()));
        let ids: Vec<_> = s.book.devices().iter().map(|d| d.id.clone()).collect();
        assert_eq!(ids, ["cam", "own", "mic", "spk"]);
        // A picked not-present endpoint stays listed and keeps its pick.
        let mut s = setup(config(&["old"], &[("old", 70)], true));
        s.book.apply_list(list(), HashSet::new());
        assert!(s.book.devices().iter().any(|d| d.id == "old"));
        assert_eq!(s.settings.mixer().sources, ["old"]);
    }

    #[test]
    fn endpoints_gone_from_windows_are_forgotten() {
        let mut s = setup(config(&["gone", "spk"], &[("gone", 10), ("spk", 20), ("other", 5)], true));
        s.book.apply_list(list(), HashSet::new());
        assert_eq!(s.settings.mixer(), config(&["spk"], &[("spk", 20)], true));
        assert!(!s.engine.sources.lock().unwrap().contains_key("gone"));
        // Nothing gone: no save.
        let saves = *s.settings.saves.lock().unwrap();
        s.book.apply_list(list(), HashSet::new());
        assert_eq!(*s.settings.saves.lock().unwrap(), saves);
    }

    #[test]
    fn picking_and_unpicking_keep_the_volume() {
        let mut s = setup(config(&[], &[("cam", 40)], true));
        s.book.set_picked("cam", true);
        // Not listed yet: ignored.
        assert!(s.settings.mixer().sources.is_empty());
        s.book.apply_list(list(), HashSet::new());
        s.book.set_picked("cam", true);
        assert_eq!(s.settings.mixer().sources, ["cam"]);
        assert!((s.engine.sources.lock().unwrap()["cam"] - 0.16).abs() < 1e-6);
        s.book.set_picked("cam", false);
        assert!(s.settings.mixer().sources.is_empty());
        assert_eq!(s.settings.mixer().volumes.get("cam"), Some(&40));
        assert!(s.engine.sources.lock().unwrap().is_empty());
    }

    #[test]
    fn volumes_apply_at_once_and_save_on_release() {
        let mut s = setup(config(&["spk"], &[], true));
        s.book.apply_list(list(), HashSet::new());
        let saves = *s.settings.saves.lock().unwrap();
        s.book.set_volume("spk", 50, false);
        assert_eq!(s.engine.sources.lock().unwrap().get("spk"), Some(&0.25));
        assert_eq!(*s.settings.saves.lock().unwrap(), saves);
        s.book.set_volume("spk", 60, true);
        assert_eq!(s.settings.mixer().volumes.get("spk"), Some(&60));
        // An unpicked endpoint's volume is saved but not played.
        s.book.set_volume("cam", 30, true);
        assert!(!s.engine.sources.lock().unwrap().contains_key("cam"));
        assert_eq!(s.settings.mixer().volumes.get("cam"), Some(&30));
    }

    #[test]
    fn turning_off_stops_all_and_keeps_the_picks() {
        let mut s = setup(config(&["spk", "cam"], &[("cam", 50)], true));
        s.book.apply_list(list(), HashSet::new());
        s.book.set_enabled(false);
        assert!(s.engine.sources.lock().unwrap().is_empty());
        assert_eq!(s.settings.mixer().sources, ["spk", "cam"]);
        s.book.set_volume("cam", 80, false);
        assert!(s.engine.sources.lock().unwrap().is_empty());
        s.book.set_enabled(true);
        assert_eq!(s.engine.sources.lock().unwrap().len(), 2);
        assert_eq!(s.engine.sources.lock().unwrap().get("cam"), Some(&0.25));
    }

    #[test]
    fn the_mic_streams_while_wpods_mic_is_played_to_a_pair() {
        let mut s = setup(config(&["own"], &[], true));
        s.book.apply_list(list(), HashSet::new());
        assert_eq!(s.mic.last(), Some(false));
        s.book.set_target(0xA);
        assert_eq!(*s.engine.target.lock().unwrap(), 0xA);
        assert_eq!(s.mic.last(), Some(true));
        s.book.set_enabled(false);
        assert_eq!(s.mic.last(), Some(false));
        s.book.set_enabled(true);
        assert_eq!(s.mic.last(), Some(true));
        s.book.detached(0xB);
        assert_eq!(*s.engine.target.lock().unwrap(), 0xA);
        s.book.detached(0xA);
        assert_eq!(*s.engine.target.lock().unwrap(), 0);
        assert_eq!(s.mic.last(), Some(false));
        s.book.set_target(0xA);
        s.book.dispose();
        assert_eq!(s.mic.last(), Some(false));
        s.book.set_picked("cam", true);
        assert_eq!(s.settings.mixer().sources, ["own"]);
    }

    #[test]
    fn a_not_present_own_mic_does_not_stream() {
        let mut s = setup(config(&["own"], &[], true));
        let mut l = list();
        l[4].state = MixerState::NotPresent;
        s.book.apply_list(l, HashSet::new());
        s.book.set_target(0xA);
        assert_eq!(s.mic.last(), Some(false));
    }

    #[test]
    fn known_pairs_are_remembered_with_the_list() {
        let mut s = setup(config(&[], &[], true));
        assert!(!s.book.knows_pairs(&[1]));
        s.book.apply_list(list(), HashSet::from([1, 2]));
        assert!(s.book.knows_pairs(&[2, 1]));
        assert!(!s.book.knows_pairs(&[3]));
    }

    #[test]
    fn a_failed_save_keeps_the_change() {
        let engine = Arc::new(FakeEngine::default());
        let settings = Arc::new(FakeSettings { config: Mutex::new(config(&[], &[], true)), saves: Mutex::new(0), fail: true });
        let mut book = Book::new(settings.clone(), Some(engine), None);
        book.apply_list(list(), HashSet::new());
        book.set_picked("spk", true);
        assert_eq!(settings.mixer().sources, ["spk"]);
    }

    #[test]
    fn without_an_engine_the_settings_still_change() {
        let settings = Arc::new(FakeSettings { config: Mutex::new(config(&[], &[], true)), saves: Mutex::new(0), fail: false });
        let mut book = Book::new(settings.clone(), None, None);
        book.apply_list(list(), HashSet::new());
        book.set_picked("spk", true);
        book.set_target(0xA);
        assert_eq!(settings.mixer().sources, ["spk"]);
    }
}
