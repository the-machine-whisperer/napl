const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

pub fn luhn_valid(digits: &str) -> bool {
    if digits.len() < 2 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    luhn_sum(digits, 1).is_multiple_of(10)
}

pub fn luhn_check_digit(body: &str) -> u32 {
    (10 - luhn_sum(body, 0) % 10) % 10
}

fn luhn_sum(digits: &str, doubled_parity: usize) -> u32 {
    digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(index, byte)| {
            let digit = u32::from(byte - b'0');
            match (index % 2 == doubled_parity, digit * 2) {
                (true, twice) if twice > 9 => twice - 9,
                (true, twice) => twice,
                (false, _) => digit,
            }
        })
        .sum()
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn is_base62(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
}

pub fn base62_alphabet() -> &'static [u8] {
    BASE62
}

pub fn base62_padded(value: u32, width: usize) -> String {
    let mut digits = Vec::new();
    let mut rest = u64::from(value);
    while rest > 0 {
        let index = usize::try_from(rest % 62).unwrap_or(0);
        digits.push(BASE62[index]);
        rest /= 62;
    }
    while digits.len() < width {
        digits.push(b'0');
    }
    digits.reverse();
    digits.into_iter().map(char::from).collect()
}

pub fn token_checksum(entropy: &str) -> String {
    base62_padded(crc32(entropy.as_bytes()), 6)
}

pub fn iban_remainder(iban: &str) -> Option<u32> {
    if iban.len() < 5 || !iban.is_ascii() {
        return None;
    }
    let (head, tail) = iban.split_at(4);
    tail.chars()
        .chain(head.chars())
        .try_fold(0u32, |remainder, symbol| {
            let value = symbol.to_digit(36)?;
            let shifted = if value >= 10 {
                remainder * 100
            } else {
                remainder * 10
            };
            Some((shifted + value) % 97)
        })
}

pub fn iban_check_digits(country: &str, basic_number: &str) -> Option<String> {
    let remainder = iban_remainder(&format!("{country}00{basic_number}"))?;
    Some(format!("{:02}", 98 - remainder))
}

pub fn iban_valid(iban: &str) -> bool {
    iban_remainder(iban) == Some(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luhn_accepts_the_wikipedia_example_and_rejects_a_changed_digit() {
        assert!(luhn_valid(&format!("{}{}", "7992739871", "3")));
        assert!(!luhn_valid(&format!("{}{}", "7992739871", "4")));
    }

    #[test]
    fn luhn_check_digit_completes_a_body() {
        assert_eq!(luhn_check_digit("7992739871"), 3);
        let body = "453201511283036";
        let full = format!("{body}{}", luhn_check_digit(body));
        assert!(luhn_valid(&full));
    }

    #[test]
    fn luhn_rejects_non_digits_and_short_input() {
        assert!(!luhn_valid(""));
        assert!(!luhn_valid("0"));
        assert!(!luhn_valid("12a4"));
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn base62_pads_to_the_requested_width() {
        assert_eq!(base62_padded(0, 6), "000000");
        assert_eq!(base62_padded(61, 6), "00000z");
        assert_eq!(base62_padded(62, 6), "000010");
        assert_eq!(base62_padded(u32::MAX, 6).len(), 6);
    }

    #[test]
    fn token_checksums_have_six_base62_characters() {
        let checksum = token_checksum("abcdefghijklmnopqrstuvwxyz0123");
        assert_eq!(checksum.len(), 6);
        assert!(checksum.bytes().all(is_base62));
    }

    #[test]
    fn iban_check_digits_match_the_published_examples() {
        assert_eq!(
            iban_check_digits("GB", "WEST12345698765432").as_deref(),
            Some("82")
        );
        assert_eq!(
            iban_check_digits("DE", "370400440532013000").as_deref(),
            Some("89")
        );
    }

    #[test]
    fn iban_validity_follows_mod_97() {
        let valid = format!("GB82{}", "WEST12345698765432");
        let broken = format!("GB83{}", "WEST12345698765432");
        assert!(iban_valid(&valid));
        assert!(!iban_valid(&broken));
        assert!(!iban_valid("GB"));
        assert!(!iban_valid("GB82 WEST"));
    }
}
