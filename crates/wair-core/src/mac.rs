//! Bluetooth addresses: 48 bits in a `u64` (Windows' `BLUETOOTH_ADDRESS`).

/// 12 uppercase hex digits, as settings keys write it: `40DA5C668CB3`.
pub fn format(address: u64) -> String { format!("{address:012X}") }

/// 12 hex digits, optionally separated by `:` or `-` (as the C# `Mac.TryParse`).
pub fn parse(text: &str) -> Option<u64> {
    let mut digits = String::with_capacity(12);
    for c in text.chars().filter(|c| !matches!(c, ':' | '-')) {
        if digits.len() == 12 || !c.is_ascii_hexdigit() {
            return None;
        }
        digits.push(c);
    }
    if digits.len() != 12 {
        return None;
    }
    u64::from_str_radix(&digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses() {
        assert_eq!(format(0x40DA_5C66_8CB3), "40DA5C668CB3");
        assert_eq!(format(0x1), "000000000001");
        assert_eq!(parse("40DA5C668CB3"), Some(0x40DA_5C66_8CB3));
        assert_eq!(parse("40:da:5c:66:8c:b3"), Some(0x40DA_5C66_8CB3));
        assert_eq!(parse("40-DA-5C-66-8C-B3"), Some(0x40DA_5C66_8CB3));
        assert_eq!(parse("40DA5C668CB"), None);
        assert_eq!(parse("40DA5C668CB300"), None);
        assert_eq!(parse("40DA5C668CBZ"), None);
        assert_eq!(parse(""), None);
    }
}
