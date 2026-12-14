//! The manager against fake Windows: links that go up and down, channels that open or fail, and
//! fake pairs behind them.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Weak;
use std::time::Duration;

use super::*;
use crate::aap;
use crate::settings::SettingsStore;
use crate::testing::*;

const PRO: u64 = 0x00AA_0000_0001;
const OTHER: u64 = 0x00AA_0000_0002;
/// AirPods Pro 2 (USB-C) and AirPods 2: product IDs from their Device ID records.
const PRO_PID: u16 = 0x2024;
const AIRPODS_2_PID: u16 = 0x200F;
const FAST: Timings = Timings { scale: 0.01 };

struct Pair {
    up: bool,
    product_id: u16,
}

#[derive(Default)]
struct World {
    pairs: BTreeMap<u64, Pair>,
    /// Results of the next opens per pair, then `Ok(airpods())`.
    opens: HashMap<u64, VecDeque<Result<Reply, u32>>>,
    opened: Vec<u64>,
    rechecks: Vec<u64>,
    default_output: Option<u64>,
    /// Disconnect requests are refused.
    refuse_disconnect: bool,
    /// A granted disconnect drops the link.
    disconnect_drops_link: bool,
    disconnects: Vec<u64>,
    hands_free: Vec<(u64, bool)>,
    /// Pairs whose Hands-Free is on in Windows.
    hands_free_on: HashSet<u64>,
    install_dates: HashMap<u64, u64>,
    old_entries: HashSet<(u64, u64)>,
}

#[derive(Default)]
struct FakeWindows {
    world: Mutex<World>,
    manager: Mutex<Weak<ConnectionManager>>,
    pairs: Mutex<Vec<Arc<FakePair>>>,
}

impl FakeWindows {
    fn w(&self) -> MutexGuard<'_, World> { lock(&self.world) }

    fn add(&self, a: u64, up: bool, product_id: u16) { self.w().pairs.insert(a, Pair { up, product_id }); }

    fn queue(&self, a: u64, results: impl IntoIterator<Item = Result<Reply, u32>>) {
        self.w().opens.entry(a).or_default().extend(results);
    }

    /// Changes a link and tells the manager, as the Bluetooth link would.
    fn set_up(&self, a: u64, up: bool) {
        self.w().pairs.get_mut(&a).unwrap().up = up;
        if let Some(m) = lock(&self.manager).upgrade() {
            m.link_changed(a, up);
        }
    }

    fn opened(&self, a: u64) -> usize { self.w().opened.iter().filter(|x| **x == a).count() }
}

impl Platform for FakeWindows {
    fn devices(&self) -> Vec<LinkDevice> {
        self.w().pairs.iter().map(|(a, p)| LinkDevice { address: *a, name: format!("Pair {a:X}"), up: p.up, product_id: p.product_id }).collect()
    }
    fn is_up(&self, a: u64) -> bool { self.w().pairs.get(&a).is_some_and(|p| p.up) }
    fn is_listed(&self, a: u64) -> bool { self.w().pairs.contains_key(&a) }
    fn product_id(&self, a: u64) -> u16 { self.w().pairs.get(&a).map_or(0, |p| p.product_id) }
    fn recheck(&self, a: u64) { self.w().rechecks.push(a) }

    fn open_aap(&self, a: u64) -> Result<Arc<dyn Transport>, u32> {
        let next = {
            let mut w = self.w();
            w.opened.push(a);
            if !w.pairs.get(&a).is_some_and(|p| p.up) {
                return Err(1167);
            }
            w.opens.get_mut(&a).and_then(VecDeque::pop_front).unwrap_or_else(|| Ok(airpods()))
        };
        let pair = FakePair::new(next?);
        lock(&self.pairs).push(pair.clone());
        Ok(pair)
    }

    fn is_default_output(&self, a: u64) -> Option<bool> { Some(self.w().default_output == Some(a)) }

    fn disconnect_audio(&self, a: u64) -> io::Result<()> {
        let (refuse, drops) = {
            let mut w = self.w();
            w.disconnects.push(a);
            (w.refuse_disconnect, w.disconnect_drops_link)
        };
        if refuse {
            return Err(io::Error::other("refused"));
        }
        if drops {
            self.set_up(a, false);
        }
        Ok(())
    }

    fn set_hands_free(&self, a: u64, enabled: bool, changing: &mut dyn FnMut()) -> io::Result<()> {
        changing();
        let mut w = self.w();
        w.hands_free.push((a, enabled));
        if enabled {
            w.hands_free_on.insert(a);
        } else {
            w.hands_free_on.remove(&a);
        }
        Ok(())
    }

    fn hands_free_enabled(&self, a: u64) -> bool { self.w().hands_free_on.contains(&a) }

    fn install_date(&self, a: u64) -> Option<u64> { self.w().install_dates.get(&a).copied() }
    fn has_entry_dated(&self, a: u64, date: u64) -> bool { self.w().old_entries.contains(&(a, date)) }
}

/// What the listener saw, owned.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Attached(u64),
    Detached(u64),
    Link(u64, bool),
    HdVoice(u64, bool),
    Other,
}

struct Rig {
    windows: Arc<FakeWindows>,
    profile: Arc<Profile>,
    seen: Arc<Mutex<Vec<Seen>>>,
    manager: Arc<ConnectionManager>,
    dir: std::path::PathBuf,
}

impl Rig {
    fn start(setup: impl FnOnce(&FakeWindows, &Profile)) -> Rig {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!("wair-conn-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        let profile = Arc::new(Profile::new(SettingsStore::open(&dir, None, |_| None), |p: &[u8]| Some(p.to_vec())));
        let windows = Arc::new(FakeWindows::default());
        setup(&windows, &profile);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let platform: Arc<dyn Platform> = windows.clone();
        let manager = Arc::new(ConnectionManager::start(profile.clone(), platform, FAST, move |e| {
            lock(&log).push(match e {
                ManagerEvent::Attached(a) => Seen::Attached(a),
                ManagerEvent::Detached(a) => Seen::Detached(a),
                ManagerEvent::LinkChanged(a, up) => Seen::Link(a, up),
                ManagerEvent::HdVoiceChanged(a, on) => Seen::HdVoice(a, on),
                _ => Seen::Other,
            })
        }));
        *lock(&windows.manager) = Arc::downgrade(&manager);
        Rig { windows, profile, seen, manager, dir }
    }

    fn seen(&self) -> Vec<Seen> { lock(&self.seen).iter().filter(|s| **s != Seen::Other).cloned().collect() }

    fn attached(&self) -> Option<u64> { self.manager.session().map(|s| s.address()) }

    fn wait_attached(&self, a: u64) { eventually(&format!("{a:X} attached"), || self.attached() == Some(a)) }

    fn idle(&self, a: u64) -> IdleReason { self.manager.devices().into_iter().find(|d| d.address == a).unwrap().idle }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.manager.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Answers the handshake but never reports a 0x09 setting.
fn silent_pair() -> Reply { Box::new(|m| if m == aap::HANDSHAKE { vec![data(&packet(0x06, &[0, 0]))] } else { vec![] }) }

#[test]
fn startup_attaches_the_last_used_pair() {
    let rig = Rig::start(|w, p| {
        w.add(PRO, true, PRO_PID);
        w.add(OTHER, true, PRO_PID);
        p.set_last_used(OTHER).unwrap();
    });
    rig.wait_attached(OTHER);
    assert_eq!(rig.windows.opened(PRO), 0);
    // A pair with the stereo mic stream: Hands-Free off by default.
    eventually("hands-free", || rig.windows.w().hands_free == [(OTHER, false)]);
    assert!(rig.seen().contains(&Seen::HdVoice(OTHER, false)));
    let devices = rig.manager.devices();
    let other = devices.iter().find(|d| d.address == OTHER).unwrap();
    assert!(other.attached && other.link_up);
    assert_eq!(other.model_number.as_deref(), Some("A2931"));
    assert!(!devices.iter().find(|d| d.address == PRO).unwrap().attached);
    // The keys the pair sent are stored.
    eventually("keys", || rig.profile.has_keys(OTHER));
}

#[test]
fn startup_without_the_last_used_takes_any_pair_that_is_up() {
    let rig = Rig::start(|w, p| {
        w.add(PRO, false, PRO_PID);
        w.add(OTHER, true, AIRPODS_2_PID);
        p.set_last_used(PRO).unwrap();
    });
    rig.wait_attached(OTHER);
    assert_eq!(rig.windows.opened(PRO), 0, "a pair whose link is down is never opened (no paging)");
    assert_eq!(rig.profile.last_used(), Some(OTHER));
    // AirPods 2 keep Hands-Free (their only mic) and start in Wide Spectrum.
    let host = rig.profile.host_settings(OTHER);
    assert!(!host.disable_hands_free);
    assert_eq!(host.mic_mode, MicMode::WideSpectrum);
    eventually("hands-free on", || rig.windows.w().hands_free == [(OTHER, true)]);
}

#[test]
fn a_busy_channel_is_retried() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.queue(PRO, [Err(170), Err(170), Err(170)]);
    });
    eventually("retrying", || rig.manager.is_retrying(PRO) || rig.attached().is_some());
    rig.wait_attached(PRO);
    assert_eq!(rig.windows.opened(PRO), 4);
    assert_eq!(rig.idle(PRO), IdleReason::None);
}

#[test]
fn retries_give_up_then_go_on_slowly() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.queue(PRO, (0..6).map(|_| Err(170)));
    });
    eventually("gave up", || rig.idle(PRO) == IdleReason::AttachGaveUp);
    assert_eq!(rig.windows.opened(PRO), 6);
    // The slow retry (30 s, scaled) then attaches, and the pair is no longer held back.
    rig.wait_attached(PRO);
    assert_eq!(rig.idle(PRO), IdleReason::None);
}

#[test]
fn link_down_detaches_and_takes_another_pair() {
    let rig = Rig::start(|w, p| {
        w.add(PRO, true, PRO_PID);
        w.add(OTHER, true, PRO_PID);
        p.set_last_used(PRO).unwrap();
    });
    rig.wait_attached(PRO);
    rig.windows.set_up(PRO, false);
    rig.wait_attached(OTHER);
    // The session is visible just before its Attached event.
    eventually("attached event", || {
        let seen = rig.seen();
        seen.iter().position(|s| *s == Seen::Detached(PRO)).is_some_and(|at| seen[at..].contains(&Seen::Attached(OTHER)))
    });
    let seen = rig.seen();
    assert!(seen.contains(&Seen::Link(PRO, false)));
    // The link comes back: the last-used pair is not taken back (OTHER is the default output only when Windows says so).
    rig.windows.set_up(PRO, true);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.attached(), Some(OTHER));
    // Windows moves its output to PRO: the session follows.
    rig.windows.w().default_output = Some(PRO);
    rig.manager.follow_default_output(PRO);
    rig.wait_attached(PRO);
}

#[test]
fn a_link_up_as_the_default_output_takes_over() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.add(OTHER, false, PRO_PID);
    });
    rig.wait_attached(PRO);
    rig.windows.w().default_output = Some(OTHER);
    rig.windows.set_up(OTHER, true);
    rig.wait_attached(OTHER);
}

#[test]
fn connect_switches_pairs() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.add(OTHER, true, PRO_PID);
    });
    rig.wait_attached(PRO);
    assert!(rig.manager.connect(PRO));
    assert!(rig.manager.connect(OTHER));
    assert_eq!(rig.attached(), Some(OTHER));
    rig.windows.set_up(PRO, false);
    eventually("link down seen", || !rig.manager.devices().iter().find(|d| d.address == PRO).unwrap().link_up);
    assert!(!rig.manager.connect(PRO), "never pages");
}

#[test]
fn disconnect_drops_the_link_and_holds_the_pair_back() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.w().disconnect_drops_link = true;
    });
    rig.wait_attached(PRO);
    assert!(rig.manager.disconnect());
    assert_eq!(rig.attached(), None);
    assert_eq!(rig.windows.w().disconnects, [PRO]);
    // The link went down, which also ends the hold.
    eventually("not held", || rig.idle(PRO) == IdleReason::None);
    rig.windows.set_up(PRO, true);
    rig.wait_attached(PRO);
    assert!(!rig.manager.disconnect() || rig.attached().is_none());
}

#[test]
fn a_link_that_stays_up_keeps_the_pair_held_back_until_connect() {
    let rig = Rig::start(|w, _| w.add(PRO, true, PRO_PID));
    rig.wait_attached(PRO);
    // Windows accepts but keeps the link (buds in a closed case): two requests.
    assert!(rig.manager.disconnect());
    assert_eq!(rig.windows.w().disconnects, [PRO, PRO]);
    assert_eq!(rig.idle(PRO), IdleReason::UserDisconnected);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.attached(), None);
    // Opening the case lets it attach again.
    rig.manager.on_case_opened(PRO);
    rig.wait_attached(PRO);
}

#[test]
fn a_refused_disconnect_attaches_the_pair_again() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.w().refuse_disconnect = true;
    });
    rig.wait_attached(PRO);
    assert!(!rig.manager.disconnect());
    rig.wait_attached(PRO);
    assert_eq!(rig.idle(PRO), IdleReason::None);
}

#[test]
fn sessions_without_a_report_are_reopened_three_times() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.queue(PRO, [Ok(silent_pair()), Ok(silent_pair()), Ok(silent_pair())]);
    });
    eventually("gave up", || rig.idle(PRO) == IdleReason::AttachGaveUp);
    assert_eq!(rig.windows.opened(PRO), 3);
    assert_eq!(rig.attached(), None);
    // A case opening tries again, and this time the pair reports.
    rig.manager.on_case_opened(PRO);
    rig.wait_attached(PRO);
    eventually("report", || rig.manager.session().unwrap().state().initial_report_done());
}

#[test]
fn a_lost_link_on_open_is_rechecked() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.queue(PRO, [Err(1167)]);
    });
    rig.wait_attached(PRO);
    assert_eq!(rig.windows.w().rechecks, [PRO]);
}

#[test]
fn the_link_lost_mid_session_tries_another_pair() {
    let rig = Rig::start(|w, p| {
        w.add(PRO, true, PRO_PID);
        w.add(OTHER, true, PRO_PID);
        p.set_last_used(PRO).unwrap();
    });
    rig.wait_attached(PRO);
    // The service ends the channel (1167) and the link is down by the time it is handled.
    rig.windows.w().pairs.get_mut(&PRO).unwrap().up = false;
    let pair = lock(&rig.windows.pairs).last().unwrap().clone();
    pair.send(wair_ipc::aap::FromService::Ended(1167).encode());
    rig.wait_attached(OTHER);
}

#[test]
fn a_new_pairing_clears_remembered_capabilities() {
    let rig = Rig::start(|w, p| {
        w.add(PRO, true, PRO_PID);
        w.w().install_dates.insert(PRO, 2000);
        p.set_capabilities(PRO, Capabilities(Capabilities::HEART_RATE)).unwrap();
        p.set_pairing_date(PRO, 1000, |_| true).unwrap();
    });
    rig.wait_attached(PRO);
    assert!(!rig.manager.session().unwrap().state().capabilities().has(Capabilities::HEART_RATE));
    assert_eq!(
        rig.profile.lock().settings.pairing_dates.get(&PRO).map(String::as_str),
        Some(crate::settings::pairing_date_text(2000).as_str())
    );
}

/// The settle time at `FAST`.
const SETTLE: Duration = Duration::from_millis(100);

#[test]
fn hands_free_that_is_on_goes_off_once_the_audio_is_set_up() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.w().hands_free_on.insert(PRO);
    });
    rig.wait_attached(PRO);
    thread::sleep(SETTLE / 2);
    assert!(rig.windows.w().hands_free.is_empty(), "not while Windows sets up the audio");
    eventually("hands-free off", || rig.windows.w().hands_free == [(PRO, false)]);
}

#[test]
fn hands_free_waits_for_a_call_to_end() {
    let rig = Rig::start(|w, _| {
        w.add(PRO, true, PRO_PID);
        w.w().hands_free_on.insert(PRO);
    });
    rig.wait_attached(PRO);
    let pair = lock(&rig.windows.pairs).last().unwrap().clone();
    pair.send(wair_ipc::aap::FromService::CallAudio(true).encode());
    eventually("call audio", || rig.manager.session().is_some_and(|s| s.call_audio()));
    thread::sleep(SETTLE * 3);
    assert!(rig.windows.w().hands_free.is_empty(), "not during a call");
    pair.send(wair_ipc::aap::FromService::CallAudio(false).encode());
    eventually("hands-free off", || rig.windows.w().hands_free == [(PRO, false)]);
}

#[test]
fn hands_free_is_left_alone_when_the_setting_changes_meanwhile() {
    let rig = Rig::start(|w, _| {
        w.add(OTHER, true, PRO_PID);
        w.w().hands_free_on.insert(OTHER);
    });
    rig.wait_attached(OTHER);
    let settings = HostSettings { disable_hands_free: false, ..rig.profile.host_settings(OTHER) };
    rig.manager.set_host_settings(OTHER, settings).unwrap();
    thread::sleep(SETTLE * 2);
    assert!(!rig.windows.w().hands_free.contains(&(OTHER, false)), "{:?}", rig.windows.w().hands_free);
    assert!(rig.windows.w().hands_free_on.contains(&OTHER));
}

#[test]
fn hd_voice_turns_windows_hands_free_off() {
    let rig = Rig::start(|w, _| w.add(PRO, true, AIRPODS_2_PID));
    rig.wait_attached(PRO);
    eventually("hands-free on", || rig.windows.w().hands_free == [(PRO, true)]);
    let settings = HostSettings { hd_voice: true, ..rig.profile.host_settings(PRO) };
    assert!(rig.manager.hd_voice_on(PRO, &settings));
    rig.manager.set_host_settings(PRO, settings).unwrap();
    assert_eq!(rig.windows.w().hands_free.last(), Some(&(PRO, false)));
    assert!(rig.seen().contains(&Seen::HdVoice(PRO, true)));
    assert!(rig.profile.host_settings(PRO).hd_voice);
}
