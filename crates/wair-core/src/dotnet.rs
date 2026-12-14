//! Enum values as .NET's `JsonStringEnumConverter` writes and reads them.
//!
//! Writing: a named value is its name; a `[Flags]` combination of named bits is the names in
//! ascending bit order joined by ", "; anything else is the number. Reading: those forms, names
//! in any case, or a plain number.

use serde_json::Value;

/// Reads a plain enum: a name from `names` (`(value, name)`) or a number that is one of the values.
pub fn read_enum(v: &Value, names: &[(u32, &str)]) -> Option<u32> {
    match v {
        Value::String(s) => names.iter().find(|(_, n)| n.eq_ignore_ascii_case(s.trim())).map(|(v, _)| *v),
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| names.iter().any(|(v, _)| v == n)),
        _ => None,
    }
}

pub fn write_enum(value: u32, names: &[(u32, &str)]) -> Value {
    names.iter().find(|(v, _)| *v == value).map_or(Value::from(value), |(_, n)| Value::from(*n))
}

/// Reads a `[Flags]` enum. `names` holds the single bits (and may hold 0).
pub fn read_flags(v: &Value, names: &[(u32, &str)]) -> Option<u32> {
    match v {
        Value::String(s) => s.split(',').try_fold(0, |acc, part| read_enum(&Value::from(part.trim()), names).map(|b| acc | b)),
        Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        _ => None,
    }
}

pub fn write_flags(value: u32, names: &[(u32, &str)]) -> Value {
    if let Some((_, n)) = names.iter().find(|(v, _)| *v == value) {
        return Value::from(*n);
    }
    let mut parts = Vec::new();
    let mut rest = value;
    let mut bits: Vec<_> = names.iter().filter(|(v, _)| *v != 0).collect();
    bits.sort_by_key(|(v, _)| *v);
    for (bit, name) in bits {
        if rest & bit == *bit {
            parts.push(*name);
            rest &= !bit;
        }
    }
    if rest != 0 || parts.is_empty() {
        return Value::from(value);
    }
    Value::from(parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEM: &[(u32, &str)] = &[(0, "None"), (1, "Off"), (2, "NoiseCancellation"), (4, "Transparency"), (8, "Adaptive")];

    #[test]
    fn flags_like_dotnet() {
        assert_eq!(write_flags(6, STEM), Value::from("NoiseCancellation, Transparency"));
        assert_eq!(write_flags(0, STEM), Value::from("None"));
        assert_eq!(write_flags(8, STEM), Value::from("Adaptive"));
        assert_eq!(write_flags(0x16, STEM), Value::from(0x16));
        assert_eq!(read_flags(&Value::from("noiseCancellation,transparency"), STEM), Some(6));
        assert_eq!(read_flags(&Value::from(" Off, Adaptive "), STEM), Some(9));
        assert_eq!(read_flags(&Value::from(10), STEM), Some(10));
        assert_eq!(read_flags(&Value::from("Off, Bogus"), STEM), None);
    }

    #[test]
    fn plain_enums() {
        let side = &[(0, "Automatic"), (1, "Right"), (2, "Left")];
        assert_eq!(read_enum(&Value::from("left"), side), Some(2));
        assert_eq!(read_enum(&Value::from(1), side), Some(1));
        assert_eq!(read_enum(&Value::from(7), side), None);
        assert_eq!(write_enum(2, side), Value::from("Left"));
        assert_eq!(write_enum(9, side), Value::from(9));
    }
}
