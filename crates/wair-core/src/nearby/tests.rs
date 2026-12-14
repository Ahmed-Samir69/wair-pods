use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use super::*;
use crate::connection::IdleReason;
use crate::device::Battery;
use crate::settings::{Capabilities, StemModes};
use crate::testing::eventually;

const ADDRESS: u64 = 0xA1B2_C3D4_E5F6;
const IRK_BYTE: u8 = 0x3C;
const ENC_BYTE: u8 = 0x5A;
const PRO_3: u16 = 0x2027;
const MAX_1: u16 = 0x200A;

/// Stands in for AES: XOR with a byte, its own inverse.
struct Xor(u8);

impl BlockCipher for Xor {
    fn encrypt_block(&self, b: &mut [u8; 16]) { b.iter_mut().for_each(|x| *x ^= self.0); }
    fn decrypt_block(&self, b: &mut [u8; 16]) { self.encrypt_block(b) }
}

/// A resolvable private address (top bits 01) whose hash matches the XOR "IRK".
fn rpa(prand: u32) -> u64 {
    let prand = (prand & 0x3F_FFFF) | 0x40_0000;
    let hash = prand ^ (u32::from(IRK_BYTE) * 0x01_0101);
    u64::from(prand) << 24 | u64::from(hash)
}

#[derive(Clone, Copy)]
struct Advert {
    model: u16,
    lid_open: bool,
    /// Status bits: 0x04 both in case, 0x10 one in case, 0x00 none.
    in_case: u8,
    left: u8,
    right: u8,
    case: u8,
    tamper: bool,
}

impl Default for Advert {
    fn default() -> Self { Self { model: PRO_3, lid_open: true, in_case: 0x10, left: 80, right: 90, case: 60, tamper: false } }
}

impl Advert {
    fn closed(self) -> Self { Self { lid_open: false, ..self } }
    fn both_in_case(self) -> Self { Self { in_case: 0x04, ..self } }

    fn bytes(self) -> Vec<u8> {
        let status = 0x20 | self.in_case;
        let pods = (self.right / 10) << 4 | (self.left / 10);
        let lid = if self.lid_open { 0x00 } else { 0x08 };
        let [lo, hi] = self.model.to_le_bytes();
        let mut data = vec![0x07, 0x19, 0x01, lo, hi, status, pods, self.case / 10, lid, 0x00, 0x00];
        let mut plain = [0u8; 16];
        plain[1..4].copy_from_slice(&[self.left, self.right, self.case]);
        if self.tamper {
            plain[1] = 10;
        }
        Xor(ENC_BYTE).encrypt_block(&mut plain);
        data.extend_from_slice(&plain);
        data
    }
}

fn device(address: u64, link_up: bool) -> KnownDevice {
    KnownDevice {
        address,
        name: "Test Pods".into(),
        model_number: None,
        link_up,
        has_keys: true,
        attached: false,
        capabilities: Capabilities::default(),
        idle: IdleReason::None,
        stem_modes: StemModes(0),
    }
}

#[derive(Default)]
struct World {
    devices: Vec<KnownDevice>,
    keys: HashMap<u64, ProximityKeys>,
    attached: Option<u64>,
    /// What `connect_audio` does: bring the link up.
    link_on_connect: bool,
    /// What `attach` answers.
    attach_ok: bool,
    connect_calls: u32,
}

#[derive(Default)]
struct FakeHost {
    world: Mutex<World>,
    nearby: OnceLock<Weak<Nearby>>,
}

impl FakeHost {
    fn w(&self) -> MutexGuard<'_, World> { lock(&self.world) }
    fn nearby(&self) -> Arc<Nearby> { self.nearby.get().and_then(Weak::upgrade).expect("nearby") }
}

impl NearbyHost for FakeHost {
    fn devices(&self) -> Vec<KnownDevice> { self.w().devices.clone() }
    fn keys(&self, address: u64) -> Option<ProximityKeys> { self.w().keys.get(&address).cloned() }
    fn cipher(&self, key: &[u8; 16]) -> Option<Box<dyn BlockCipher + Send>> { Some(Box::new(Xor(key[0]))) }

    fn connect_audio(&self, address: u64) -> io::Result<()> {
        let up = {
            let mut w = self.w();
            w.connect_calls += 1;
            w.link_on_connect
        };
        if up {
            self.w().devices.iter_mut().filter(|d| d.address == address).for_each(|d| d.link_up = true);
            let nearby = self.nearby();
            thread::spawn(move || nearby.link_changed(address, true));
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "no audio endpoint"))
        }
    }

    fn attach(&self, address: u64) -> bool {
        let mut w = self.w();
        if w.attach_ok {
            w.attached = Some(address);
        }
        w.attach_ok
    }

    fn attached(&self) -> Option<u64> { self.w().attached }
}

struct Rig {
    host: Arc<FakeHost>,
    nearby: Arc<Nearby>,
    events: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn new(link_up: bool) -> Self {
        let host = Arc::new(FakeHost::default());
        {
            let mut w = host.w();
            w.devices.push(device(ADDRESS, link_up));
            w.keys.insert(ADDRESS, ProximityKeys { irk: [IRK_BYTE; 16], enc_key: [ENC_BYTE; 16] });
        }
        let events = Arc::new(Mutex::new(Vec::new()));
        let e = events.clone();
        let nearby = Arc::new(Nearby::start(host.clone(), Timings { scale: 0.01 }, move |ev| {
            lock(&e).push(match ev {
                NearbyEvent::OffersChanged => "offers".to_string(),
                NearbyEvent::NearbyChanged => "nearby".to_string(),
                NearbyEvent::CaseOpened(a) => format!("opened {a:X}"),
                NearbyEvent::CaseUpdated(c) => format!("case lid {}", c.lid_open),
            })
        }));
        host.nearby.set(Arc::downgrade(&nearby)).ok();
        Self { host, nearby, events }
    }

    fn send(&self, advert: Advert) { self.nearby.advert(rpa(0x12_3456), 1, -60, &advert.bytes()) }

    fn offer(&self) -> Option<NearbyOffer> { self.nearby.offers().into_iter().next() }
    fn state(&self) -> Option<OfferState> { self.offer().map(|o| o.state) }
    fn took(&self) -> Vec<String> { std::mem::take(&mut *lock(&self.events)) }
}

#[test]
fn the_lid_opening_offers_the_pair_and_closing_removes_it() {
    let rig = Rig::new(false);
    rig.send(Advert::default().closed());
    assert_eq!(rig.state(), None);
    assert!(rig.nearby.is_nearby(ADDRESS));
    rig.took();

    rig.send(Advert::default());
    let offer = rig.offer().expect("offer");
    assert_eq!(offer.state, OfferState::Offer);
    assert_eq!(offer.model.name, "AirPods Pro 3");
    assert_eq!(offer.name, "Test Pods");
    assert_eq!(offer.batteries.left, Battery::new(Some(80), crate::device::BatteryStatus::Discharging));
    assert_eq!(rig.took(), ["offers", "case lid true", format!("opened {ADDRESS:X}").as_str()]);

    // Same levels: no change. New levels: the offer follows.
    rig.send(Advert::default());
    assert_eq!(rig.took(), ["case lid true"]);
    rig.send(Advert { left: 70, ..Advert::default() });
    assert_eq!(rig.offer().unwrap().batteries.left.percent, Some(70));

    // A lid counts as closed once the flag stays closed (1 s scaled), even with no advert after.
    rig.took();
    rig.send(Advert::default().closed());
    assert_eq!(rig.state(), Some(OfferState::Offer));
    eventually("lid closed", || rig.state().is_none());
    eventually("case closed", || lock(&rig.events).contains(&"case lid false".to_string()));
}

/// Issue #61: while buds are taken out, adverts alternate between lid open and lid closed.
#[test]
fn a_flickering_lid_flag_keeps_one_offer() {
    let rig = Rig::new(false);
    rig.send(Advert::default().closed());
    rig.send(Advert::default());
    assert_eq!(rig.state(), Some(OfferState::Offer));
    rig.took();
    for _ in 0..20 {
        rig.send(Advert::default().closed());
        assert_eq!(rig.state(), Some(OfferState::Offer));
        rig.send(Advert::default());
    }
    let took = rig.took();
    assert!(!took.iter().any(|e| e == "offers" || e.starts_with("opened") || e == "case lid false"), "{took:?}");
    // Closing with both buds in counts at once.
    rig.send(Advert::default().closed().both_in_case());
    assert_eq!(rig.state(), None);
}

#[test]
fn adverts_of_other_pairs_or_tampered_ones_do_nothing() {
    let rig = Rig::new(false);
    rig.nearby.advert(rpa(0x12_3456) ^ 1, 1, -60, &Advert::default().bytes());
    rig.send(Advert { tamper: true, ..Advert::default() });
    // A public address, or the "lost" report, is no advert either.
    rig.nearby.advert(rpa(0x12_3456), 0, -60, &Advert::default().bytes());
    rig.nearby.advert(rpa(0x12_3456), 1, -127, &Advert::default().bytes());
    assert_eq!(rig.state(), None);
    assert!(!rig.nearby.is_nearby(ADDRESS));
    assert!(rig.took().is_empty());
}

#[test]
fn a_pair_connected_to_windows_is_not_offered() {
    let rig = Rig::new(true);
    rig.send(Advert::default().closed());
    rig.send(Advert::default());
    assert_eq!(rig.state(), None);
    assert!(!rig.nearby.is_nearby(ADDRESS));
    // The case still reports its opening, for the connection manager.
    assert!(rig.took().contains(&format!("opened {ADDRESS:X}")));
}

#[test]
fn windows_connecting_keeps_the_offer_as_connected_until_the_link_drops() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    rig.nearby.link_changed(ADDRESS, true);
    assert_eq!(rig.state(), Some(OfferState::Connected));
    rig.nearby.link_changed(ADDRESS, false);
    assert_eq!(rig.state(), None);
}

#[test]
fn a_dismissal_lasts_until_the_lid_opens_again() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    rig.nearby.dismiss(ADDRESS);
    assert_eq!(rig.state(), None);
    rig.send(Advert::default());
    assert_eq!(rig.state(), None);
    // A lid reopened within the settle time is the same opening.
    rig.send(Advert::default().closed());
    rig.send(Advert::default());
    assert_eq!(rig.state(), None);
    rig.send(Advert::default().closed());
    eventually("lid closed", || lock(&rig.events).contains(&"case lid false".to_string()));
    rig.send(Advert::default());
    assert_eq!(rig.state(), Some(OfferState::Offer));
}

#[test]
fn both_buds_in_the_closed_case_is_not_nearby_and_silence_means_gone() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    assert!(rig.nearby.is_nearby(ADDRESS));
    rig.send(Advert::default().closed().both_in_case());
    assert!(!rig.nearby.is_nearby(ADDRESS));

    rig.send(Advert { in_case: 0, ..Advert::default() });
    assert!(rig.nearby.is_nearby(ADDRESS));
    rig.took();
    // 45 s scaled: gone, the offer is removed and the lid forgotten.
    eventually("gone", || !rig.nearby.is_nearby(ADDRESS));
    assert_eq!(rig.state(), None);
    eventually("events", || !lock(&rig.events).is_empty());
    assert!(rig.took().contains(&"nearby".to_string()));
}

#[test]
fn single_battery_models_are_offered_when_they_appear() {
    let rig = Rig::new(false);
    let max = Advert { model: MAX_1, left: 50, right: 0, case: 0, ..Advert::default() };
    let max = Advert { in_case: 0, ..max };
    rig.send(max.closed());
    let offer = rig.offer().expect("offer");
    assert!(offer.model.single_battery);
    assert_eq!(offer.batteries.headphone.percent, Some(50));
    assert!(!rig.took().iter().any(|e| e.starts_with("case") || e.starts_with("opened")));

    rig.nearby.dismiss(ADDRESS);
    rig.send(max);
    assert_eq!(rig.state(), None);
    eventually("gone", || !rig.nearby.is_nearby(ADDRESS));
    rig.send(max);
    assert_eq!(rig.state(), Some(OfferState::Offer));
    // Before its first attach (no model number) a lid-like flag still raises no case opening.
    rig.took();
    rig.send(Advert { in_case: 0x10, ..max }.closed());
    rig.send(Advert { in_case: 0x10, ..max });
    assert!(!rig.took().iter().any(|e| e.starts_with("opened")));
}

#[test]
fn connect_waits_for_the_link_then_attaches() {
    let rig = Rig::new(false);
    {
        let mut w = rig.host.w();
        w.link_on_connect = true;
        w.attach_ok = true;
    }
    rig.send(Advert::default());
    rig.nearby.connect(ADDRESS);
    assert_eq!(rig.state(), Some(OfferState::Connected));
    assert_eq!(rig.host.w().attached, Some(ADDRESS));
    assert_eq!(rig.host.w().connect_calls, 1);
    // A second Connect on a connected offer does nothing.
    rig.nearby.connect(ADDRESS);
    assert_eq!(rig.host.w().connect_calls, 1);
}

#[test]
fn no_link_within_the_budget_fails_and_retry_connects_again() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    rig.nearby.connect(ADDRESS);
    assert_eq!(rig.state(), Some(OfferState::Failed));

    {
        let mut w = rig.host.w();
        w.link_on_connect = true;
        w.attach_ok = true;
    }
    rig.nearby.connect(ADDRESS);
    assert_eq!(rig.state(), Some(OfferState::Connected));
}

#[test]
fn an_attach_that_lands_later_still_counts() {
    let rig = Rig::new(false);
    rig.host.w().link_on_connect = true;
    rig.send(Advert::default());
    let host = rig.host.clone();
    let nearby = rig.nearby.clone();
    let late = thread::spawn(move || {
        eventually("connecting", || nearby.offers().first().is_some_and(|o| o.state == OfferState::Connecting) && host.w().connect_calls == 1);
        thread::sleep(Duration::from_millis(20));
        host.w().attached = Some(ADDRESS);
        nearby.attached(ADDRESS);
    });
    rig.nearby.connect(ADDRESS);
    late.join().unwrap();
    assert_eq!(rig.state(), Some(OfferState::Connected));
}

#[test]
fn cancelling_a_connect_goes_back_to_the_offer() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    let nearby = rig.nearby.clone();
    let canceller = thread::spawn(move || {
        eventually("connecting", || nearby.offers().first().is_some_and(|o| o.state == OfferState::Connecting));
        nearby.cancel_connect();
    });
    rig.nearby.connect(ADDRESS);
    canceller.join().unwrap();
    assert_eq!(rig.state(), Some(OfferState::Offer));
}

#[test]
fn a_closed_lid_does_not_end_a_connect_in_progress() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    let nearby = rig.nearby.clone();
    let lid = thread::spawn(move || {
        eventually("connecting", || nearby.offers().first().is_some_and(|o| o.state == OfferState::Connecting));
        nearby.advert(rpa(0x12_3456), 1, -60, &Advert::default().closed().bytes());
        assert_eq!(nearby.offers().first().map(|o| o.state), Some(OfferState::Connecting));
    });
    rig.nearby.connect(ADDRESS);
    lid.join().unwrap();
    // It failed with the lid closed and a bud in the case: hidden.
    assert_eq!(rig.state(), None);
}

#[test]
fn losing_the_keys_or_the_pairing_drops_the_pair() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    assert!(rig.offer().is_some());
    rig.took();
    rig.host.w().keys.clear();
    rig.nearby.devices_changed();
    assert_eq!(rig.state(), None);
    assert!(!rig.nearby.is_nearby(ADDRESS));
    assert_eq!(rig.took(), ["offers", "nearby"]);
    rig.send(Advert::default().closed());
    rig.send(Advert::default());
    assert_eq!(rig.state(), None);

    // Keys back: adverts resolve again (the address cache was cleared).
    rig.host.w().keys.insert(ADDRESS, ProximityKeys { irk: [IRK_BYTE; 16], enc_key: [ENC_BYTE; 16] });
    rig.nearby.devices_changed();
    rig.send(Advert::default().closed());
    rig.send(Advert::default());
    assert_eq!(rig.state(), Some(OfferState::Offer));
}

#[test]
fn a_renamed_pair_renames_its_offer() {
    let rig = Rig::new(false);
    rig.send(Advert::default());
    rig.host.w().devices[0].name = "Renamed".into();
    rig.nearby.devices_changed();
    assert_eq!(rig.offer().unwrap().name, "Renamed");
}
