//! What nearby AirPods say in the clear, for a pair without proximity keys: the levels in steps of
//! 10 %, charging, the lid and the buds in the case. An adapter AAP cannot use never gets the keys,
//! so this is all the app knows of the pair then.
//!
//! Without the keys nothing ties an advert to a pair: every pair of a model looks alike. A pair
//! stands for the strongest recent signal of its model, and only one close by (a pair in use is
//! within a few metres; a neighbour's is usually weaker).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::models::{self, AirPodsModel};
use crate::proximity::{self, PodBatteries};

/// An address not heard for this long is forgotten.
const FRESH: Duration = Duration::from_secs(30);
/// Weaker than this is across the room or next door.
const NEAR_RSSI: i16 = -70;
/// Windows reports a device it stopped hearing with this RSSI and its old payload: not an advert.
const LOST_RSSI: i16 = -127;

/// One advertising pair, as its last advert shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glimpse {
    /// The advertising (rotating) address, not the pair's.
    pub address: u64,
    pub model: &'static AirPodsModel,
    pub batteries: PodBatteries,
    pub lid_open: bool,
    /// At least one bud in the case.
    pub bud_in_case: bool,
    pub both_in_case: bool,
}

struct Seen {
    glimpse: Glimpse,
    /// Smoothed: one weak or strong advert does not swap two pairs.
    rssi: i16,
    at: Instant,
}

#[derive(Default)]
pub struct Glance {
    seen: HashMap<u64, Seen>,
}

impl Glance {
    /// A BLE advert (the manufacturer payload after Apple's company ID). The glimpse when it is a
    /// paired pair's proximity advert of a known model.
    pub fn advert(&mut self, address: u64, address_type: u8, rssi: i16, data: &[u8], now: Instant) -> Option<Glimpse> {
        if rssi == LOST_RSSI || !proximity::is_valid(address, address_type, data) {
            return None;
        }
        let model = models::from_proximity_id(proximity::model_id(data))?;
        let glimpse = Glimpse {
            address,
            model,
            batteries: proximity::read_clear(data, model.single_battery),
            lid_open: proximity::is_lid_open(data),
            bud_in_case: proximity::is_bud_in_case(data),
            both_in_case: proximity::are_both_in_case(data),
        };
        self.seen.retain(|_, s| now.saturating_duration_since(s.at) < FRESH);
        let rssi = self.seen.get(&address).map_or(rssi, |s| ((i32::from(s.rssi) * 3 + i32::from(rssi)) / 4) as i16);
        self.seen.insert(address, Seen { glimpse, rssi, at: now });
        Some(glimpse)
    }

    /// The closest pair of the model heard lately, if it is near.
    pub fn of(&self, model: &AirPodsModel, now: Instant) -> Option<Glimpse> {
        self.seen
            .values()
            .filter(|s| s.glimpse.model.name == model.name && now.saturating_duration_since(s.at) < FRESH && s.rssi >= NEAR_RSSI)
            .max_by_key(|s| s.rssi)
            .map(|s| s.glimpse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Battery, BatteryStatus};

    const A: u64 = 0x7081_940D_FBAA;
    const B: u64 = 0x5081_940D_FB01;

    /// A Pro 3 (0x2027) advert: left first, L 80 / R 90 charging / case 60, lid open, one bud in.
    fn advert() -> Vec<u8> {
        let mut d = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x30, 0x98, 0x26, 0x00, 0x00, 0x00];
        d.extend_from_slice(&[0; 16]);
        d
    }

    #[test]
    fn reads_the_clear_part() {
        let mut g = Glance::default();
        let now = Instant::now();
        let seen = g.advert(A, 1, -50, &advert(), now).unwrap();
        assert_eq!(seen.model.name, "AirPods Pro 3");
        assert_eq!(seen.batteries.right, Battery::new(Some(90), BatteryStatus::Charging));
        assert!(seen.lid_open && seen.bud_in_case && !seen.both_in_case);
        assert_eq!(g.of(seen.model, now), Some(seen));
        assert!(g.of(models::from_proximity_id(0x2014).unwrap(), now).is_none(), "another model");
    }

    #[test]
    fn ignores_what_is_not_a_pair() {
        let mut g = Glance::default();
        let now = Instant::now();
        assert!(g.advert(A, 0, -50, &advert(), now).is_none(), "public address");
        assert!(g.advert(A, 1, LOST_RSSI, &advert(), now).is_none(), "lost device");
        let mut unknown = advert();
        unknown[3] = 0x99;
        assert!(g.advert(A, 1, -50, &unknown, now).is_none(), "unknown model");
    }

    #[test]
    fn the_closest_recent_pair_of_the_model() {
        let mut g = Glance::default();
        let now = Instant::now();
        let mut other = advert();
        other[6] = 0x22;
        g.advert(A, 1, -60, &advert(), now);
        g.advert(B, 1, -45, &other, now);
        let model = models::from_proximity_id(0x2027).unwrap();
        assert_eq!(g.of(model, now).unwrap().address, B);
        // One weak advert of B does not hand it over at once.
        g.advert(B, 1, -75, &other, now);
        assert_eq!(g.of(model, now).unwrap().address, B);
        // Far away only: nobody.
        let mut far = Glance::default();
        far.advert(A, 1, -85, &advert(), now);
        assert!(far.of(model, now).is_none());
        // Not heard for 30 s: gone.
        assert!(g.of(model, now + FRESH).is_none());
    }
}
