//! The Mac-like "nearby" popup logic (`NearbyService.cs`).
//!
//! An advert counts only when its address resolves with the IRK of a paired pair that has proximity
//! keys, and when its encrypted levels confirm the clear ones. An offer appears when that pair's lid
//! opens (first advert with the lid open after closed or unseen) with at least one bud in the case,
//! while its link to Windows is down; closing the lid removes it unless it is connecting.
//! [`Nearby::dismiss`] removes it, and only the next opening shows it again. Single-battery models
//! (AirPods Max) have no lid or case signal: their offer appears when the pair starts advertising
//! after being gone, and a dismissal lasts until it is gone again. 45 s without adverts = gone
//! (offer removed, lid state forgotten).
//!
//! The adverts come from the platform's BLE scan ([`Nearby::advert`]); link and device changes come
//! from the connection manager's events ([`Nearby::link_changed`], [`Nearby::devices_changed`],
//! [`Nearby::attached`]). Listeners run on those callers' threads, outside every lock, only on a
//! real change; they must not block.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::connection::KnownDevice;
use crate::mac;
use crate::models::{self, AirPodsModel};
use crate::proximity::{self, BlockCipher, PodBatteries};
use crate::session::Timings;
use crate::settings::ProximityKeys;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferState {
    Offer,
    Connecting,
    Connected,
    /// Windows refused the connect request, no link within 10 s, or attaching failed; Retry =
    /// connect again.
    Failed,
}

/// One nearby pair offered for connecting.
#[derive(Clone, Debug, PartialEq)]
pub struct NearbyOffer {
    pub address: u64,
    pub name: String,
    pub model: &'static AirPodsModel,
    pub batteries: PodBatteries,
    pub state: OfferState,
}

impl NearbyOffer {
    fn on_windows_connected(&mut self) {
        if matches!(self.state, OfferState::Offer | OfferState::Failed) {
            self.state = OfferState::Connected;
        }
    }

    fn should_hide_for_lid(&self, lid_open: bool, bud_in_case: bool) -> bool {
        !self.model.single_battery && !lid_open && bud_in_case && self.state != OfferState::Connecting
    }

    fn complete(mut self, mut result: OfferState, link_up: bool, lid_open: bool, bud_in_case: bool) -> Option<Self> {
        if result == OfferState::Connected && !link_up {
            result = OfferState::Failed;
        }
        self.state = result;
        (!self.should_hide_for_lid(lid_open, bud_in_case)).then_some(self)
    }
}

/// A checked advert of a paired pair with a case.
#[derive(Clone, Debug, PartialEq)]
pub struct CaseAdvertisement {
    pub address: u64,
    pub name: String,
    pub model: &'static AirPodsModel,
    pub batteries: PodBatteries,
    pub lid_open: bool,
    pub bud_in_case: bool,
}

#[derive(Debug)]
pub enum NearbyEvent<'a> {
    /// [`Nearby::offers`] changed.
    OffersChanged,
    /// [`Nearby::is_nearby`] changed for some pair.
    NearbyChanged,
    /// A pair's case lid opened, or a bud left the case, whatever the link state (hand it to
    /// `ConnectionManager::on_case_opened`). Not for single-battery models.
    CaseOpened(u64),
    /// Every checked advert of a pair with a case.
    CaseUpdated(&'a CaseAdvertisement),
}

/// What the nearby logic needs from the rest of the app.
pub trait NearbyHost: Send + Sync + 'static {
    /// The paired pairs (`ConnectionManager::devices`).
    fn devices(&self) -> Vec<KnownDevice>;
    fn keys(&self, address: u64) -> Option<ProximityKeys>;
    /// AES-128 keyed with `key`.
    fn cipher(&self, key: &[u8; 16]) -> Option<Box<dyn BlockCipher + Send>>;
    /// Asks Windows to connect the pair's audio: the only place that pages the AirPods.
    fn connect_audio(&self, address: u64) -> io::Result<()>;
    /// Switches the session to the pair (`ConnectionManager::connect`); blocks.
    fn attach(&self, address: u64) -> bool;
    /// The address of the attached session.
    fn attached(&self) -> Option<u64>;
}

type Listener = Arc<dyn Fn(NearbyEvent) + Send + Sync>;

const GONE_MS: u64 = 45_000;
/// While buds are taken out, adverts alternate between "lid open" and "lid closed" several times a
/// second (issue #61): a lid counts as closed once the flag has stayed closed this long, or at once
/// when both buds are in.
const LID_CLOSED_MS: u64 = 1_000;
const CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Windows reports a device it stopped hearing (~60 s after its last advert) with RSSI -127 and
/// that advert's old payload: not an advert.
const LOST_RSSI: i16 = -127;
const MISS_LOG_INTERVAL: Duration = Duration::from_secs(10);
/// Advertising addresses (RPAs rotate about every 15 min) remembered before the cache is cleared.
const MAX_RESOLVED: usize = 256;

static CONNECTS: AtomicU64 = AtomicU64::new(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

struct Pair {
    address: u64,
    keys: ProximityKeys,
    irk: Box<dyn BlockCipher + Send>,
    enc: Box<dyn BlockCipher + Send>,
    name: String,
    model_number: Option<String>,
    link_up: bool,
    present: bool,
    lid_open: bool,
    /// Last advert's bud-in-case flag.
    bud_in_case: bool,
    /// Last advert: lid closed with both buds in the case (the case sends a short burst, then goes silent).
    in_closed_case: bool,
    /// The first "lid closed" advert while the lid still counts as open.
    closed_since: Option<Instant>,
    /// The last case advert, sent again when the lid then counts as closed.
    last_case: Option<CaseAdvertisement>,
    last_seen: Instant,
    generation: u64,
    offer: Option<NearbyOffer>,
    /// The connect in progress: its id, and whether the link came up since it began.
    connect: Option<(u64, bool)>,
}

impl Pair {
    fn nearby(&self) -> bool { self.present && !self.link_up && !self.in_closed_case }
}

/// Counts adverts dropped for one reason, logged once per 10 s.
#[derive(Default)]
struct Tally {
    count: u32,
    since: Option<Instant>,
}

impl Tally {
    fn add(&mut self, what: &str) {
        let now = Instant::now();
        let since = *self.since.get_or_insert(now);
        self.count += 1;
        if now - since >= MISS_LOG_INTERVAL {
            log::info!("nearby: {} proximity adverts {what} in the last {} ms", self.count, (now - since).as_millis());
            *self = Tally::default();
        }
    }
}

#[derive(Default)]
struct State {
    pairs: HashMap<u64, Pair>,
    /// Advertising address -> pair, `None` = not ours.
    resolved: HashMap<u64, Option<u64>>,
    generation: u64,
    misses: Tally,
    drops: Tally,
    /// Bumped on every attach, for [`Nearby::connect`]'s wait.
    attaches: u64,
    stopped: bool,
}

struct Shared {
    host: Arc<dyn NearbyHost>,
    listener: Listener,
    timings: Timings,
    state: Mutex<State>,
    /// Wakes the expiry thread and the connect waits.
    changed: Condvar,
    /// Serializes refreshes, so an older device list never overwrites a newer one.
    refresh: Mutex<()>,
}

#[derive(Default)]
struct Raise {
    offers: bool,
    nearby: bool,
}

impl Shared {
    fn raise(&self, r: Raise) {
        if r.offers {
            (self.listener)(NearbyEvent::OffersChanged);
        }
        if r.nearby {
            (self.listener)(NearbyEvent::NearbyChanged);
        }
    }
}

pub struct Nearby {
    shared: Arc<Shared>,
    expiry: Mutex<Option<JoinHandle<()>>>,
}

impl Nearby {
    /// Reads the paired pairs and starts the expiry timer. Hand the scan's adverts to [`Self::advert`].
    pub fn start(host: Arc<dyn NearbyHost>, timings: Timings, listener: impl Fn(NearbyEvent) + Send + Sync + 'static) -> Self {
        log::info!("nearby: start");
        let shared = Arc::new(Shared {
            host,
            listener: Arc::new(listener),
            timings,
            state: Mutex::default(),
            changed: Condvar::new(),
            refresh: Mutex::new(()),
        });
        let nearby = Self { shared: shared.clone(), expiry: Mutex::new(None) };
        nearby.devices_changed();
        let handle = thread::Builder::new().name("nearby-expiry".into()).spawn(move || expiry_loop(&shared)).expect("nearby thread");
        *lock(&nearby.expiry) = Some(handle);
        nearby
    }

    /// The current offers.
    pub fn offers(&self) -> Vec<NearbyOffer> {
        let st = lock(&self.shared.state);
        let mut offers: Vec<_> = st.pairs.values().filter_map(|p| p.offer.clone()).collect();
        offers.sort_by_key(|o| o.address);
        offers
    }

    /// "Connected to another device": the pair's adverts are seen (resolved with its keys, last
    /// one less than 45 s ago) while its link to Windows is down, unless the last one said both buds
    /// are in the closed case.
    pub fn is_nearby(&self, address: u64) -> bool { lock(&self.shared.state).pairs.get(&address).is_some_and(Pair::nearby) }

    /// One Apple proximity advert: the manufacturer payload after company ID 0x004C.
    /// `address_type` is 1 for a random address.
    pub fn advert(&self, address: u64, address_type: u8, rssi: i16, data: &[u8]) {
        if rssi == LOST_RSSI || !proximity::is_valid(address, address_type, data) {
            return;
        }
        let s = &self.shared;
        let mut raise = Raise::default();
        let mut case_update = None;
        let mut case_opened = None;
        {
            let mut st = lock(&s.state);
            let st = &mut *st;
            if st.stopped {
                return;
            }
            let pair = match st.resolved.get(&address) {
                Some(p) => *p,
                None => {
                    let p = st.pairs.values().find(|p| proximity::resolves(&*p.irk, address)).map(|p| p.address);
                    if st.resolved.len() >= MAX_RESOLVED {
                        st.resolved.clear();
                    }
                    st.resolved.insert(address, p);
                    p
                }
            };
            let Some(pair) = pair.and_then(|a| st.pairs.get_mut(&a)) else {
                st.misses.add("matched no paired AirPods");
                return;
            };
            // The resolved address never expires and bytes 5-8 are clear: an advert counts only when
            // its encrypted levels confirm the clear ones, so a captured advert with flipped bits does nothing.
            let model = pair
                .offer
                .as_ref()
                .map(|o| o.model)
                .or_else(|| models::from_proximity_id(proximity::model_id(data)))
                .or_else(|| pair.model_number.as_deref().and_then(models::from_model_number))
                .unwrap_or(&models::UNKNOWN);
            let previous = pair.offer.as_ref().map(|o| o.batteries).unwrap_or_default();
            let Some(batteries) = proximity::read_batteries(data, &*pair.enc, model.single_battery, &previous) else {
                st.drops.add("dropped (encrypted levels do not confirm the clear ones)");
                return;
            };
            let was_nearby = pair.nearby();
            let was_open = pair.lid_open;
            let was_bud_in_case = pair.bud_in_case;
            let arrived = !pair.present;
            let was_closing = pair.closed_since.is_some();
            raise.offers = update(pair, data, model, batteries, s.timings.ms(LID_CLOSED_MS));
            if arrived || (!was_closing && pair.closed_since.is_some()) {
                // The expiry thread may be waiting with no pair present, or not for this lid.
                s.changed.notify_all();
            }
            if !model.single_battery {
                let c = CaseAdvertisement {
                    address: pair.address,
                    name: pair.name.clone(),
                    model,
                    batteries,
                    lid_open: pair.lid_open,
                    bud_in_case: pair.bud_in_case,
                };
                pair.last_case = Some(c.clone());
                case_update = Some(c);
            }
            raise.nearby = pair.nearby() != was_nearby;
            // The advert's model: a pair seen before its first attach has no model number yet.
            if ((!was_open && pair.lid_open) || (was_bud_in_case && !pair.bud_in_case)) && !model.single_battery {
                case_opened = Some(pair.address);
            }
        }
        s.raise(raise);
        if let Some(c) = &case_update {
            (s.listener)(NearbyEvent::CaseUpdated(c));
        }
        if let Some(a) = case_opened {
            (s.listener)(NearbyEvent::CaseOpened(a));
        }
    }

    /// A pair's link to Windows changed (`ManagerEvent::LinkChanged`).
    pub fn link_changed(&self, address: u64, up: bool) {
        let s = &self.shared;
        let mut raise = Raise::default();
        {
            let mut st = lock(&s.state);
            if let Some(pair) = st.pairs.get_mut(&address) {
                let was_nearby = pair.nearby();
                raise.offers = set_link_up(pair, up);
                raise.nearby = pair.nearby() != was_nearby;
            }
        }
        s.changed.notify_all();
        s.raise(raise);
    }

    /// A session was attached (`ManagerEvent::Attached`).
    pub fn attached(&self, _address: u64) {
        lock(&self.shared.state).attaches += 1;
        self.shared.changed.notify_all();
    }

    /// The paired pairs or their keys changed (`ManagerEvent::DevicesChanged`, new keys).
    pub fn devices_changed(&self) {
        let s = &self.shared;
        let _serial = lock(&s.refresh);
        let devices = s.host.devices();
        // Ciphers are made outside the state lock, only for keys that changed.
        let known: HashMap<u64, ProximityKeys> = lock(&s.state).pairs.values().map(|p| (p.address, p.keys.clone())).collect();
        let mut fresh = HashMap::new();
        for d in &devices {
            let Some(keys) = s.host.keys(d.address) else { continue };
            if known.get(&d.address) == Some(&keys) {
                fresh.insert(d.address, (keys, None));
                continue;
            }
            let ciphers = s.host.cipher(&proximity::irk_cipher_key(&keys.irk)).zip(s.host.cipher(&keys.enc_key));
            if ciphers.is_none() {
                log::warn!("nearby: no cipher for {}", mac::format(d.address));
                continue;
            }
            fresh.insert(d.address, (keys, ciphers));
        }

        let mut raise = Raise::default();
        {
            let mut st = lock(&s.state);
            let st = &mut *st;
            st.generation += 1;
            let generation = st.generation;
            let mut keys_changed = false;
            for d in &devices {
                let Some((keys, ciphers)) = fresh.remove(&d.address) else { continue };
                let pair = match (st.pairs.get_mut(&d.address), ciphers) {
                    (Some(pair), None) => pair,
                    (pair, Some((irk, enc))) => {
                        keys_changed = true;
                        if let Some(pair) = pair {
                            pair.keys = keys;
                            pair.irk = irk;
                            pair.enc = enc;
                            pair
                        } else {
                            log::info!("nearby: pair {} added (has keys), link up {}", mac::format(d.address), d.link_up);
                            st.pairs.entry(d.address).or_insert(Pair {
                                address: d.address,
                                keys,
                                irk,
                                enc,
                                name: String::new(),
                                model_number: None,
                                link_up: false,
                                present: false,
                                lid_open: false,
                                bud_in_case: false,
                                in_closed_case: false,
                                closed_since: None,
                                last_case: None,
                                last_seen: Instant::now(),
                                generation,
                                offer: None,
                                connect: None,
                            })
                        }
                    }
                    // Its keys were read while the pair was gone; the next refresh adds it.
                    (None, None) => continue,
                };
                pair.generation = generation;
                pair.model_number.clone_from(&d.model_number);
                if pair.name != d.name {
                    pair.name.clone_from(&d.name);
                    if let Some(offer) = &mut pair.offer {
                        offer.name.clone_from(&d.name);
                        raise.offers = true;
                    }
                }
                let was_nearby = pair.nearby();
                raise.offers |= set_link_up(pair, d.link_up);
                raise.nearby |= pair.nearby() != was_nearby;
            }
            st.pairs.retain(|&a, pair| {
                if pair.generation == generation {
                    return true;
                }
                log::info!("nearby: pair {} removed (unpaired or keys gone)", mac::format(a));
                raise.offers |= pair.offer.is_some();
                raise.nearby |= pair.nearby();
                keys_changed = true;
                false
            });
            if keys_changed {
                st.resolved.clear();
            }
        }
        s.changed.notify_all();
        s.raise(raise);
    }

    /// User clicked Connect (or Retry): asks Windows to connect audio, waits up to 10 s for the
    /// link, then switches the session to this pair. Blocks until done.
    pub fn connect(&self, address: u64) {
        let s = &self.shared;
        let id = CONNECTS.fetch_add(1, Ordering::Relaxed);
        {
            let mut st = lock(&s.state);
            let Some(pair) = st.pairs.get_mut(&address) else {
                log::info!("nearby: connect {}: ignored, no pair", mac::format(address));
                return;
            };
            let link_up = pair.link_up;
            let Some(offer) = pair.offer.as_mut().filter(|o| matches!(o.state, OfferState::Offer | OfferState::Failed)) else {
                log::info!("nearby: connect {}: ignored, offer {:?}", mac::format(address), pair.offer.as_ref().map(|o| o.state));
                return;
            };
            log::info!("nearby: connect {}: offer {:?} -> Connecting, link up {link_up}", mac::format(address), offer.state);
            offer.state = OfferState::Connecting;
            // A Retry after a failed attach finds the link up already.
            pair.connect = Some((id, link_up));
        }
        s.raise(Raise { offers: true, nearby: false });

        // One budget for link up and attach. A refused request still waits: Windows or the AirPods
        // may connect anyway, and only "no link" or "no attach" within the budget is a failure.
        let deadline = Instant::now() + s.timings.ms(CONNECT_TIMEOUT_MS);
        match s.host.connect_audio(address) {
            Ok(()) => log::info!("nearby: connect {}: audio connect requested", mac::format(address)),
            Err(e) => log::info!("nearby: connect {}: audio connect refused: {e}", mac::format(address)),
        }
        let mut result = OfferState::Failed;
        match self.wait_link(address, id, deadline) {
            Some(true) => {
                log::info!("nearby: connect {}: link up, attaching", mac::format(address));
                let attached = s.host.attach(address) || self.wait_attach(address, deadline);
                log::info!("nearby: connect {}: attached {attached}", mac::format(address));
                if attached {
                    result = OfferState::Connected;
                }
            }
            Some(false) => log::info!("nearby: connect {}: no link within the budget", mac::format(address)),
            None => log::info!("nearby: connect {}: cancelled", mac::format(address)),
        }

        let changed = {
            let mut st = lock(&s.state);
            match st.pairs.get_mut(&address) {
                Some(pair) if pair.connect.is_some_and(|(c, _)| c == id) && pair.offer.is_some() => {
                    pair.connect = None;
                    let offer = pair.offer.take().expect("offer");
                    pair.offer = offer.complete(result, pair.link_up, pair.lid_open, pair.bud_in_case);
                    true
                }
                _ => false,
            }
        };
        log::info!("nearby: connect {}: {result:?}{}", mac::format(address), if changed { "" } else { " (offer already changed, not applied)" });
        if changed {
            s.raise(Raise { offers: true, nearby: false });
        }
    }

    /// `Some(true)` once the link is up, `Some(false)` at the deadline, `None` when cancelled.
    fn wait_link(&self, address: u64, id: u64, deadline: Instant) -> Option<bool> {
        let s = &self.shared;
        let mut st = lock(&s.state);
        loop {
            match st.pairs.get(&address).and_then(|p| p.connect) {
                Some((c, true)) if c == id => return Some(true),
                Some((c, false)) if c == id => {}
                _ => return None,
            }
            let now = Instant::now();
            if now >= deadline {
                return Some(false);
            }
            st = s.changed.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// `host.attach` failed, but its retries (or the link-up attach) may still attach the pair
    /// within the budget.
    fn wait_attach(&self, address: u64, deadline: Instant) -> bool {
        let s = &self.shared;
        loop {
            let seen = lock(&s.state).attaches;
            if s.host.attached() == Some(address) {
                return true;
            }
            let mut st = lock(&s.state);
            while st.attaches == seen {
                let now = Instant::now();
                if now >= deadline || st.stopped {
                    return false;
                }
                st = s.changed.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
    }

    /// Stops waiting for every connect in progress; those offers go back to [`OfferState::Offer`].
    pub fn cancel_connect(&self) {
        let changed = {
            let mut st = lock(&self.shared.state);
            let mut changed = false;
            for pair in st.pairs.values_mut() {
                if let (Some(_), Some(offer)) = (pair.connect.take(), &mut pair.offer) {
                    log::info!("nearby: connect {} cancelled: offer {:?} -> Offer", mac::format(pair.address), offer.state);
                    offer.state = OfferState::Offer;
                    changed = true;
                }
            }
            changed
        };
        self.shared.changed.notify_all();
        self.shared.raise(Raise { offers: changed, nearby: false });
    }

    /// "Not now" (or the UI closing a Connected offer): hides the offer until the lid closes and opens again.
    pub fn dismiss(&self, address: u64) {
        let changed = {
            let mut st = lock(&self.shared.state);
            match st.pairs.get_mut(&address) {
                Some(pair) if pair.offer.is_some() => {
                    log::info!("nearby: offer {} dismissed (was {:?})", mac::format(address), pair.offer.as_ref().map(|o| o.state));
                    pair.connect = None;
                    pair.offer = None;
                    true
                }
                _ => false,
            }
        };
        self.shared.changed.notify_all();
        self.shared.raise(Raise { offers: changed, nearby: false });
    }

    pub fn stop(&self) {
        {
            let mut st = lock(&self.shared.state);
            if st.stopped {
                return;
            }
            log::info!("nearby: stop");
            st.stopped = true;
            for pair in st.pairs.values_mut() {
                pair.connect = None;
            }
        }
        self.shared.changed.notify_all();
        if let Some(handle) = lock(&self.expiry).take() {
            handle.join().ok();
        }
    }
}

impl Drop for Nearby {
    fn drop(&mut self) { self.stop() }
}

// Under the state lock; `model` and `batteries` come from the advert's check.
fn update(pair: &mut Pair, data: &[u8], model: &'static AirPodsModel, batteries: PodBatteries, settle: Duration) -> bool {
    let now = Instant::now();
    pair.last_seen = now;
    let arrived = !pair.present;
    if arrived {
        log::info!("nearby: {} arrived (adverts seen), link up {}", mac::format(pair.address), pair.link_up);
        pair.present = true;
    }
    let was_open = pair.lid_open;
    if proximity::is_lid_open(data) {
        pair.closed_since = None;
        pair.lid_open = true;
    } else if !was_open || proximity::are_both_in_case(data) || model.single_battery {
        pair.closed_since = None;
        pair.lid_open = false;
    } else {
        let since = *pair.closed_since.get_or_insert(now);
        if now.duration_since(since) >= settle {
            pair.closed_since = None;
            pair.lid_open = false;
        }
    }
    let bud_in_case = proximity::is_bud_in_case(data);
    if arrived || was_open != pair.lid_open || bud_in_case != pair.bud_in_case {
        log::info!(
            "nearby: {} lid {}, bud in case {bud_in_case}, link up {}",
            mac::format(pair.address),
            if pair.lid_open { "open" } else { "closed" },
            pair.link_up
        );
    }
    pair.bud_in_case = bud_in_case;
    pair.in_closed_case = !pair.lid_open && proximity::are_both_in_case(data);
    if let Some(offer) = &mut pair.offer {
        if offer.should_hide_for_lid(pair.lid_open, bud_in_case) {
            log::info!("nearby: offer {} removed: lid closed (was {:?})", mac::format(pair.address), offer.state);
            pair.offer = None;
            return true;
        }
        if offer.batteries == batteries {
            return false;
        }
        offer.batteries = batteries;
        return true;
    }
    if pair.link_up {
        return false;
    }
    // AirPods Max have no lid or case signal: offered on arrival (after 45 s unseen). Others: the
    // lid opening with a bud in the case.
    let opened = if model.single_battery { arrived } else { pair.lid_open && !was_open && bud_in_case };
    if !opened {
        return false;
    }
    pair.offer = Some(NearbyOffer { address: pair.address, name: pair.name.clone(), model, batteries, state: OfferState::Offer });
    log::info!("nearby: offer {} created ({})", mac::format(pair.address), model.name);
    true
}

// Under the state lock. Windows connecting on its own keeps the same popup (as Connected); only an
// explicit dismissal or a reliable case close ends it. An explicit connect still waits for its attach.
fn set_link_up(pair: &mut Pair, up: bool) -> bool {
    if pair.link_up != up {
        log::info!(
            "nearby: {} link {}, connect waiting {}, offer {:?}",
            mac::format(pair.address),
            if up { "up" } else { "down" },
            pair.connect.is_some(),
            pair.offer.as_ref().map(|o| o.state)
        );
    }
    pair.link_up = up;
    if !up {
        if pair.offer.as_ref().is_some_and(|o| o.state == OfferState::Connected) {
            pair.offer = None;
            return true;
        }
        return false;
    }
    if let Some((_, link)) = &mut pair.connect {
        *link = true;
    }
    match &mut pair.offer {
        Some(offer) if matches!(offer.state, OfferState::Offer | OfferState::Failed) => {
            log::info!("nearby: offer {} kept as connected: link up (was {:?})", mac::format(pair.address), offer.state);
            offer.on_windows_connected();
            true
        }
        _ => false,
    }
}

fn expiry_loop(s: &Shared) {
    let gone = s.timings.ms(GONE_MS);
    let settle = s.timings.ms(LID_CLOSED_MS);
    let mut st = lock(&s.state);
    loop {
        if st.stopped {
            return;
        }
        let now = Instant::now();
        let mut raise = Raise::default();
        let mut cases = Vec::new();
        let mut next: Option<Instant> = None;
        for pair in st.pairs.values_mut().filter(|p| p.present) {
            // A lid that stayed closed with no advert saying otherwise since.
            if let Some(since) = pair.closed_since {
                if since + settle > now {
                    next = Some(next.map_or(since + settle, |n| n.min(since + settle)));
                } else {
                    pair.closed_since = None;
                    pair.lid_open = false;
                    log::info!("nearby: {} lid closed (stayed closed)", mac::format(pair.address));
                    if pair.offer.as_ref().is_some_and(|o| o.should_hide_for_lid(false, pair.bud_in_case)) {
                        log::info!("nearby: offer {} removed: lid closed", mac::format(pair.address));
                        pair.offer = None;
                        raise.offers = true;
                    }
                    if let Some(c) = &pair.last_case {
                        cases.push(CaseAdvertisement { lid_open: false, ..c.clone() });
                    }
                }
            }
            let due = pair.last_seen + gone;
            if due > now {
                next = Some(next.map_or(due, |n| n.min(due)));
                continue;
            }
            raise.nearby |= pair.nearby();
            pair.present = false;
            pair.lid_open = false;
            pair.closed_since = None;
            // So the first advert after the absence neither misses nor fakes a "bud left the case" edge.
            pair.bud_in_case = false;
            log::info!("nearby: {} gone (no adverts for 45 s), offer {:?}", mac::format(pair.address), pair.offer.as_ref().map(|o| o.state));
            if pair.offer.as_ref().is_some_and(|o| matches!(o.state, OfferState::Offer | OfferState::Failed)) {
                pair.offer = None;
                raise.offers = true;
            }
        }
        if raise.offers || raise.nearby || !cases.is_empty() {
            drop(st);
            s.raise(raise);
            for c in &cases {
                (s.listener)(NearbyEvent::CaseUpdated(c));
            }
            st = lock(&s.state);
            continue;
        }
        st = match next {
            Some(due) => s.changed.wait_timeout(st, due.saturating_duration_since(now)).unwrap_or_else(|e| e.into_inner()).0,
            None => s.changed.wait(st).unwrap_or_else(|e| e.into_inner()),
        };
    }
}

#[cfg(test)]
mod tests;
