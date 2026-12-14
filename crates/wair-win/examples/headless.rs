//! Runs the app's core (Bluetooth link, connection manager, nearby logic, BLE scan) without an
//! interface, against the installed service, and logs what happens. Opening an AirPods case nearby
//! shows its adverts and, with the link down, an offer.
//!
//!   cargo run -p wair-win --example headless -- [--seconds N] [--real-profile] [--apply-hands-free]
//!
//! By default it works on a copy of the C# profile (in %TEMP%\wair-headless), so the real
//! settings are never written, and it does not change Windows' Hands-Free service. While the C#
//! app holds the AAP channel the service answers 170 (busy) and the manager keeps retrying.

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use wair_core::connection::{LinkDevice, ManagerEvent, Platform};
use wair_core::nearby::NearbyEvent;
use wair_core::device::Change;
use wair_core::profile::Profile;
use wair_core::session::{Event, Timings, Transport};
use wair_core::settings::SettingsStore;
use wair_win::platform::WinPlatform;
use wair_win::runtime::{AppEvent, Runtime};

struct Logger(Instant);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Info }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{:>8.3} {:<5} {}", self.0.elapsed().as_secs_f64(), r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

/// Windows, with Hands-Free changes only logged unless asked for.
struct Guarded {
    windows: WinPlatform,
    hands_free: bool,
}

impl Platform for Guarded {
    fn devices(&self) -> Vec<LinkDevice> { self.windows.devices() }
    fn is_up(&self, a: u64) -> bool { self.windows.is_up(a) }
    fn is_listed(&self, a: u64) -> bool { self.windows.is_listed(a) }
    fn product_id(&self, a: u64) -> u16 { self.windows.product_id(a) }
    fn recheck(&self, a: u64) { self.windows.recheck(a) }
    fn open_aap(&self, a: u64) -> Result<Arc<dyn Transport>, u32> { self.windows.open_aap(a) }
    fn is_default_output(&self, a: u64) -> Option<bool> { self.windows.is_default_output(a) }
    fn disconnect_audio(&self, a: u64) -> io::Result<()> { self.windows.disconnect_audio(a) }
    fn set_hands_free(&self, a: u64, enabled: bool, changing: &mut dyn FnMut()) -> io::Result<()> {
        if self.hands_free {
            return self.windows.set_hands_free(a, enabled, changing);
        }
        log::info!("hands-free {}: would {} (pass --apply-hands-free)", wair_core::mac::format(a), if enabled { "enable" } else { "disable" });
        Ok(())
    }
    fn hands_free_enabled(&self, a: u64) -> bool { self.windows.hands_free_enabled(a) }
    fn install_date(&self, a: u64) -> Option<u64> { self.windows.install_date(a) }
    fn has_entry_dated(&self, a: u64, date: u64) -> bool { self.windows.has_entry_dated(a, date) }
}

fn main() {
    static LOGGER: OnceLock<Logger> = OnceLock::new();
    log::set_logger(LOGGER.get_or_init(|| Logger(Instant::now()))).expect("logger");
    log::set_max_level(log::LevelFilter::Info);

    let args: Vec<String> = std::env::args().skip(1).collect();
    let seconds: u64 = args.iter().position(|a| a == "--seconds").and_then(|i| args.get(i + 1)?.parse().ok()).unwrap_or(30);
    let real = args.iter().any(|a| a == "--real-profile");
    let hands_free = args.iter().any(|a| a == "--apply-hands-free");

    let source = SettingsStore::default_dir().expect("LOCALAPPDATA");
    let dir = if real {
        source
    } else {
        let copy = std::env::temp_dir().join("wair-headless");
        std::fs::create_dir_all(&copy).expect("profile copy");
        for f in ["settings.json", "keys.bin"] {
            if let Err(e) = std::fs::copy(source.join(f), copy.join(f)) {
                log::warn!("{f} not copied: {e}");
            }
        }
        copy
    };
    log::info!("profile: {}", if real { "the real one".to_string() } else { PathBuf::from(&dir).display().to_string() });
    let store = SettingsStore::open(&dir, None, |b| wair_win::dpapi::unprotect(b).ok());
    for w in &store.warnings {
        log::warn!("settings: {w}");
    }
    let profile = Arc::new(Profile::new(store, |b| wair_win::dpapi::protect(b).ok()));

    let runtime = Runtime::start(profile, |windows| Arc::new(Guarded { windows, hands_free }), Timings::default(), |e| match e {
        AppEvent::Manager(ManagerEvent::Session(a, Event::Changed(c))) if c != Change::BATTERY => {
            log::info!("session {}: changed {:#06X}", wair_core::mac::format(a), c.0)
        }
        AppEvent::Manager(ManagerEvent::Session(_, Event::Packet(_) | Event::Changed(_) | Event::VoiceData(_))) => {}
        AppEvent::Manager(ManagerEvent::DevicesChanged) => {}
        AppEvent::Nearby(NearbyEvent::CaseUpdated(c)) => log::info!(
            "case {}: lid {}, bud in case {}, L {:?} R {:?} case {:?}",
            wair_core::mac::format(c.address),
            if c.lid_open { "open" } else { "closed" },
            c.bud_in_case,
            c.batteries.left.percent,
            c.batteries.right.percent,
            c.batteries.case.percent
        ),
        e => log::info!("event: {e:?}"),
    });
    let conn = runtime.manager.clone();

    std::thread::sleep(Duration::from_secs(seconds));
    for d in conn.devices() {
        log::info!(
            "device {}: model {:?}, link {}, attached {}, keys {}, idle {:?}",
            wair_core::mac::format(d.address),
            d.model_number,
            if d.link_up { "up" } else { "down" },
            d.attached,
            d.has_keys,
            d.idle
        );
    }
    if let Some(s) = conn.session() {
        let st = s.state();
        log::info!("session: status {:?}, listening mode {:?}, left {:?}, right {:?}", st.status, st.listening_mode(), st.left_battery(), st.right_battery());
    }
    for o in runtime.nearby.offers() {
        log::info!("offer {}: {} {:?}", wair_core::mac::format(o.address), o.model.name, o.state);
    }
    runtime.stop();
    log::info!("stopped");
}
