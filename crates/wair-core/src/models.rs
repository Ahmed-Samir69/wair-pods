//! The AirPods models: names, illustrations, baseline features, keyed by the AAP 0x1D model number
//! (Apple support 109525) and by the Bluetooth product ID in proximity adverts (`Models.cs`).

use crate::settings::Capabilities as C;

/// One model. `single_battery`: one battery (AirPods Max) instead of left, right and case.
/// `stereo_mic`: the AAP 0x58 stereo mic stream (H2 models).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AirPodsModel {
    pub name: &'static str,
    /// Illustration key.
    pub art: &'static str,
    pub capabilities: C,
    pub single_battery: bool,
    pub stereo_mic: bool,
}

impl AirPodsModel {
    /// The 3D animation's file stem, if there is one for this model.
    pub fn animation(&self) -> Option<&'static str> {
        Some(match self.name {
            "AirPods 1" => "airpods-1",
            "AirPods 2" => "airpods-2",
            "AirPods 3" => "airpods-3",
            "AirPods 4" => "airpods-4",
            "AirPods 4 (ANC)" | "AirPods 5" => "airpods-4-anc",
            "AirPods Pro 1" => "airpods-pro",
            "AirPods Pro 2" => "airpods-pro-2",
            "AirPods Pro 3" => "airpods-pro-3",
            "AirPods Max 1" | "AirPods Max 2" => "airpods-max",
            _ => return None,
        })
    }
}

/// A model not in the table: the plain AirPods illustration, no baseline features; the stereo mic is tried.
pub const UNKNOWN: AirPodsModel =
    AirPodsModel { name: "AirPods", art: "airpods", capabilities: C(0), single_battery: false, stereo_mic: true };

// Baselines per Apple's AirPods User Guide and Apple support 104979; EarDetection covers Max head detection.
const AIRPODS_1_2: u32 = C::EAR_DETECTION | C::MIC_SIDE;
const CONTROLS: u32 = C::PRESS_SPEED | C::HOLD_DURATION | C::TONE_VOLUME;
const AIRPODS_3: u32 = AIRPODS_1_2 | CONTROLS;
const AIRPODS_4: u32 = AIRPODS_3 | C::PERSONALIZED_VOLUME;
const AIRPODS_4_ANC: u32 = AIRPODS_4 | C::LISTENING_MODE | C::ADAPTIVE | C::CONVERSATION_AWARENESS | C::ONE_BUD_ANC;
const PRO_1: u32 = AIRPODS_3 | C::LISTENING_MODE | C::ONE_BUD_ANC;
const PRO_2: u32 = AIRPODS_4_ANC | C::ALLOW_OFF | C::HEARING_AID | C::MEDIA_ASSIST;
const MAX_1: u32 = C::EAR_DETECTION | CONTROLS | C::LISTENING_MODE;
const MAX_2: u32 = MAX_1 | C::ADAPTIVE | C::CONVERSATION_AWARENESS | C::PERSONALIZED_VOLUME;

const fn model(name: &'static str, art: &'static str, caps: u32, single_battery: bool, stereo_mic: bool) -> AirPodsModel {
    AirPodsModel { name, art, capabilities: C(caps), single_battery, stereo_mic }
}

/// Model, proximity product IDs, model numbers (the first is used when only the product ID is known).
/// Stereo mic: H2 models only; W1/H1 models never answer the stream's START.
const TABLE: &[(AirPodsModel, &[u16], &[&str])] = &[
    (model("AirPods 1", "airpods", AIRPODS_1_2, false, false), &[0x2002], &["A1523", "A1722"]),
    (model("AirPods 2", "airpods", AIRPODS_1_2, false, false), &[0x200F], &["A2032", "A2031"]),
    (model("AirPods 3", "airpods", AIRPODS_3, false, false), &[0x2013], &["A2565", "A2564"]),
    (model("AirPods 4", "airpods4", AIRPODS_4, false, true), &[0x2019], &["A3053", "A3050", "A3054"]),
    (model("AirPods 4 (ANC)", "airpods4", AIRPODS_4_ANC, false, true), &[0x201B], &["A3056", "A3055", "A3057"]),
    (model("AirPods 5", "airpods4", AIRPODS_4_ANC, false, true), &[0x2030, 0x2036], &["A3531", "A3532", "A3533", "A3439", "A3440", "A3441"]),
    (model("AirPods Pro 1", "pro", PRO_1, false, false), &[0x200E], &["A2084", "A2083"]),
    (model("AirPods Pro 2", "pro", PRO_2, false, true), &[0x2014, 0x2024], &["A2931", "A2699", "A2698", "A3047", "A3048", "A3049"]),
    (model("AirPods Pro 3", "pro", PRO_2 | C::HEART_RATE, false, true), &[0x2027], &["A3063", "A3064", "A3065"]),
    (model("AirPods Max 1", "max", MAX_1, true, false), &[0x200A, 0x201F], &["A2096", "A3184"]),
    (model("AirPods Max 2", "max", MAX_2, true, true), &[], &["A3454"]),
];

/// The model for a proximity advert's product ID (bytes 3-4, little-endian).
pub fn from_proximity_id(id: u16) -> Option<&'static AirPodsModel> {
    TABLE.iter().find(|(_, ids, _)| ids.contains(&id)).map(|(m, _, _)| m)
}

/// A model number standing in for 0x1D until the AirPods send theirs.
pub fn model_number_of(product_id: u16) -> Option<&'static str> {
    TABLE.iter().find(|(_, ids, _)| ids.contains(&product_id)).map(|(_, _, numbers)| numbers[0])
}

/// The model for an AAP 0x1D model number, in any case.
pub fn from_model_number(number: &str) -> Option<&'static AirPodsModel> {
    TABLE.iter().find(|(_, _, numbers)| numbers.iter().any(|n| n.eq_ignore_ascii_case(number))).map(|(m, _, _)| m)
}

/// False only for a known model without the stereo mic stream; unknown models are tried.
pub fn has_stereo_mic(number: Option<&str>) -> bool { number.and_then(from_model_number).unwrap_or(&UNKNOWN).stereo_mic }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_models_up() {
        assert_eq!(from_proximity_id(0x2027).unwrap().name, "AirPods Pro 3");
        assert_eq!(from_proximity_id(0x2024).unwrap().name, "AirPods Pro 2");
        assert_eq!(from_proximity_id(0x1234), None);
        assert_eq!(model_number_of(0x2014), Some("A2931"));
        assert_eq!(from_model_number("a2698").unwrap().name, "AirPods Pro 2");
        assert!(from_model_number("A3454").unwrap().single_battery);
        assert!(from_model_number("A3063").unwrap().capabilities.has(C::HEART_RATE));
        assert!(!from_model_number("A2698").unwrap().capabilities.has(C::HEART_RATE));
        assert!(has_stereo_mic(None));
        assert!(!has_stereo_mic(Some("A2084")));
        assert_eq!(from_model_number("A3056").unwrap().animation(), Some("airpods-4-anc"));
        assert_eq!(UNKNOWN.animation(), None);
    }

    #[test]
    fn ids_and_numbers_are_unique() {
        let ids: Vec<u16> = TABLE.iter().flat_map(|(_, ids, _)| ids.iter().copied()).collect();
        let numbers: Vec<String> = TABLE.iter().flat_map(|(_, _, n)| n.iter().map(|s| s.to_ascii_uppercase())).collect();
        for (i, id) in ids.iter().enumerate() {
            assert!(!ids[i + 1..].contains(id), "{id:#06X}");
        }
        for (i, n) in numbers.iter().enumerate() {
            assert!(!numbers[i + 1..].contains(n), "{n}");
        }
    }
}
