//! Apple's Continuity "proximity pairing" advert from a nearby pair (`Proximity.cs`): the
//! manufacturer payload after company ID 0x004C, 27 bytes, type 0x07.
//!
//! Layout: \[1\] length 0x19, \[2\] 0x01 = paired, \[3..4\] model, \[5\] status (bit 5 = left first),
//! \[6\] pod nibbles, \[7\] charging flags | case nibble, \[8\] lid (bit 3 = closed),
//! \[11..26\] AES-128-ECB with the pair's ENC_KEY.
//!
//! The AES itself is the caller's (Windows CNG in `wair-win`), through [`BlockCipher`].

use crate::device::{Battery, BatteryStatus};

/// AES-128 on one 16-byte block, with the key fixed at creation.
pub trait BlockCipher {
    fn encrypt_block(&self, block: &mut [u8; 16]);
    fn decrypt_block(&self, block: &mut [u8; 16]);
}

/// The batteries of a nearby pair; `headphone` instead of the others for single-battery models.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PodBatteries {
    pub left: Battery,
    pub right: Battery,
    pub case: Battery,
    pub headphone: Battery,
}

const LENGTH: usize = 27;
const MAX_NIBBLE: u8 = 10;
const MAX_LEVEL: u8 = 100;
const ABSENT: u8 = 0xFF;

/// A paired-state advert from a resolvable private address (random, top bits 01).
pub fn is_valid(address: u64, address_type: u8, data: &[u8]) -> bool {
    address_type == 1 && address >> 46 == 0b01 && data.len() == LENGTH && data[0] == 0x07 && data[1] as usize == LENGTH - 2 && data[2] == 0x01
}

/// Bytes 3-4, little-endian: Apple's Bluetooth product ID.
pub fn model_id(data: &[u8]) -> u16 { u16::from_le_bytes([data[3], data[4]]) }

pub fn is_lid_open(data: &[u8]) -> bool { data[8] & 0x08 == 0 }

/// Status bit 2 (both in case), bit 4 (one in case) or bit 6 (this bud in case).
pub fn is_bud_in_case(data: &[u8]) -> bool { data[5] & 0x54 != 0 }

/// Status bit 2: both buds in the case.
pub fn are_both_in_case(data: &[u8]) -> bool { data[5] & 0x04 != 0 }

/// The AES key for [`resolves`]: AAP delivers the IRK least-significant byte first, AES takes it reversed.
pub fn irk_cipher_key(irk: &[u8; 16]) -> [u8; 16] {
    let mut key = *irk;
    key.reverse();
    key
}

/// Bluetooth Core Vol 3 Part H 2.2.2: the low 24 bits (hash) equal ah(IRK, prand = the next 24 bits).
/// `irk` is a cipher keyed with [`irk_cipher_key`].
pub fn resolves(irk: &(impl BlockCipher + ?Sized), address: u64) -> bool {
    let mut block = [0u8; 16];
    block[13] = (address >> 40) as u8;
    block[14] = (address >> 32) as u8;
    block[15] = (address >> 24) as u8;
    irk.encrypt_block(&mut block);
    let hash = u32::from(block[13]) << 16 | u32::from(block[14]) << 8 | u32::from(block[15]);
    u64::from(hash) == address & 0xFF_FFFF
}

/// Exact levels from the encrypted payload when they confirm the clear nibbles (×10, within
/// 10 %): no level disagrees and at least one agrees. Otherwise `None` (tampered, or not this
/// pair). A decrypted level that is neither valid nor 0xFF (absent) keeps `previous`'s value.
/// `enc_key` is a cipher keyed with the ENC_KEY as received.
pub fn read_batteries(data: &[u8], enc_key: &(impl BlockCipher + ?Sized), single: bool, previous: &PodBatteries) -> Option<PodBatteries> {
    let left_first = data[5] & 0x20 != 0;
    let mut plain: [u8; 16] = data[11..27].try_into().ok()?;
    enc_key.decrypt_block(&mut plain);
    let clear = read_clear(data, single);

    if single {
        let clear = clear.headphone;
        let headphone = plain[1..=3]
            .iter()
            .find(|&&v| v & 0x7F <= MAX_LEVEL)
            .map_or(previous.headphone, |&v| from_level(v, previous.headphone));
        return (agree(clear, headphone) == Some(true)).then_some(PodBatteries { headphone, ..Default::default() });
    }

    let left = from_level(plain[if left_first { 1 } else { 2 }], previous.left);
    let right = from_level(plain[if left_first { 2 } else { 1 }], previous.right);
    let case = from_level(plain[3], previous.case);
    let checks = [agree(clear.left, left), agree(clear.right, right), agree(clear.case, case)];
    let confirmed = !checks.contains(&Some(false)) && checks.contains(&Some(true));
    confirmed.then_some(PodBatteries { left, right, case, headphone: Battery::default() })
}

/// The levels anyone can read: tens of percent from the nibbles, and the charging flags. No key
/// needed, and nothing proves the advert is a given pair's.
pub fn read_clear(data: &[u8], single: bool) -> PodBatteries {
    let left_first = data[5] & 0x20 != 0;
    let (low, high, flags) = (data[6] & 0x0F, data[6] >> 4, data[7] >> 4);
    if single {
        return PodBatteries { headphone: from_nibble(low, flags & 1 != 0), ..Default::default() };
    }
    let (left_bit, right_bit) = if left_first { (1, 2) } else { (2, 1) };
    PodBatteries {
        left: from_nibble(if left_first { low } else { high }, flags & left_bit != 0),
        right: from_nibble(if left_first { high } else { low }, flags & right_bit != 0),
        case: from_nibble(data[7] & 0x0F, flags & 4 != 0),
        headphone: Battery::default(),
    }
}

fn from_nibble(nibble: u8, charging: bool) -> Battery {
    if nibble <= MAX_NIBBLE {
        Battery::new(Some(nibble * 10), if charging { BatteryStatus::Charging } else { BatteryStatus::Discharging })
    } else {
        Battery::default()
    }
}

// Bit 7 = charging, bits 0-6 = level.
fn from_level(value: u8, previous: Battery) -> Battery {
    if value == ABSENT {
        return Battery::default();
    }
    let level = value & 0x7F;
    if level <= MAX_LEVEL {
        Battery::new(Some(level), if value >= 0x80 { BatteryStatus::Charging } else { BatteryStatus::Discharging })
    } else {
        previous
    }
}

// None = nothing to compare (either side absent).
fn agree(clear: Battery, decrypted: Battery) -> Option<bool> {
    Some(clear.percent?.abs_diff(decrypted.percent?) <= 10)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for AES: XOR with a byte, its own inverse.
    struct Xor(u8);

    impl BlockCipher for Xor {
        fn encrypt_block(&self, b: &mut [u8; 16]) { b.iter_mut().for_each(|x| *x ^= self.0); }
        fn decrypt_block(&self, b: &mut [u8; 16]) { self.encrypt_block(b) }
    }

    /// An advert for a Pro 3 with left first, clear nibbles L 8 / R 9 / case 6, the right bud charging.
    fn advert(plain: [u8; 16], key: &Xor) -> Vec<u8> {
        let mut data = vec![0x07, 0x19, 0x01, 0x27, 0x20, 0x20, 0x98, 0x26, 0x00, 0x00, 0x00];
        let mut sealed = plain;
        key.encrypt_block(&mut sealed);
        data.extend_from_slice(&sealed);
        data
    }

    fn plain(left: u8, right: u8, case: u8) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[1..4].copy_from_slice(&[left, right, case]);
        p
    }

    const ADDRESS: u64 = 0x7081_940D_FBAA;

    #[test]
    fn header_checks() {
        let key = Xor(0x5A);
        let data = advert(plain(83, 0x80 | 91, 64), &key);
        assert!(is_valid(ADDRESS, 1, &data));
        assert!(!is_valid(ADDRESS, 0, &data), "public address");
        assert!(!is_valid(0xC081_940D_FBAA, 1, &data), "static random address");
        assert!(!is_valid(ADDRESS, 1, &data[..26]));
        assert_eq!(model_id(&data), 0x2027);
        assert!(is_lid_open(&data));
        assert!(!is_bud_in_case(&data));
        assert_eq!(irk_cipher_key(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])[0], 16);
    }

    #[test]
    fn exact_levels_when_they_confirm_the_nibbles() {
        let key = Xor(0x5A);
        let data = advert(plain(83, 0x80 | 91, 64), &key);
        let b = read_batteries(&data, &key, false, &PodBatteries::default()).unwrap();
        assert_eq!(b.left, Battery::new(Some(83), BatteryStatus::Discharging));
        assert_eq!(b.right, Battery::new(Some(91), BatteryStatus::Charging));
        assert_eq!(b.case, Battery::new(Some(64), BatteryStatus::Discharging));
    }

    #[test]
    fn right_first_swaps_the_buds() {
        let key = Xor(0x5A);
        let mut data = advert(plain(91, 83, 64), &key);
        // Right first: the low nibble is the right bud (90), the high one the left (80).
        data[5] &= !0x20;
        data[6] = 0x89;
        let b = read_batteries(&data, &key, false, &PodBatteries::default()).unwrap();
        assert_eq!(b.left.percent, Some(83));
        assert_eq!(b.right.percent, Some(91));
    }

    #[test]
    fn rejects_levels_that_contradict_the_nibbles() {
        let key = Xor(0x5A);
        // Decrypted with the wrong key: random-looking levels.
        let data = advert(plain(83, 91, 64), &key);
        assert_eq!(read_batteries(&data, &Xor(0x33), false, &PodBatteries::default()), None);
        // The right level is far from its nibble (90).
        let data = advert(plain(83, 40, 64), &key);
        assert_eq!(read_batteries(&data, &key, false, &PodBatteries::default()), None);
    }

    #[test]
    fn absent_and_invalid_levels() {
        let key = Xor(0x5A);
        let previous = PodBatteries { case: Battery::new(Some(61), BatteryStatus::Discharging), ..Default::default() };
        // Case level 0x7F is invalid: the previous case value stays. Right is absent.
        let data = advert(plain(83, 0xFF, 0x7F), &key);
        let b = read_batteries(&data, &key, false, &previous).unwrap();
        assert_eq!(b.right, Battery::default());
        assert_eq!(b.case.percent, Some(61));
    }

    #[test]
    fn clear_levels_need_no_key() {
        let data = advert(plain(83, 0x80 | 91, 64), &Xor(0x5A));
        let b = read_clear(&data, false);
        assert_eq!(b.left, Battery::new(Some(80), BatteryStatus::Discharging));
        assert_eq!(b.right, Battery::new(Some(90), BatteryStatus::Charging));
        assert_eq!(b.case, Battery::new(Some(60), BatteryStatus::Discharging));
        let mut data = data;
        data[7] = 0x0F;
        assert_eq!(read_clear(&data, false).case, Battery::default(), "no case level");
        data[6] = 0x07;
        assert_eq!(read_clear(&data, true).headphone.percent, Some(70));
    }

    #[test]
    fn single_battery_models() {
        let key = Xor(0x5A);
        let mut data = advert(plain(0xFF, 58, 0xFF), &key);
        data[3..5].copy_from_slice(&0x201Fu16.to_le_bytes());
        data[6] = 0x06;
        let b = read_batteries(&data, &key, true, &PodBatteries::default()).unwrap();
        assert_eq!(b.headphone.percent, Some(58));
        assert_eq!(b.left, Battery::default());
    }
}
