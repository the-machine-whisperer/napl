#![cfg(feature = "proto")]

const BASE62: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

pub const IBAN_LENGTHS: &[(&str, usize)] = &[
    ("AD", 24),
    ("AT", 20),
    ("BE", 16),
    ("BG", 22),
    ("CH", 21),
    ("CY", 28),
    ("CZ", 24),
    ("DE", 22),
    ("DK", 18),
    ("EE", 20),
    ("ES", 24),
    ("FI", 18),
    ("FR", 27),
    ("GB", 22),
    ("GR", 27),
    ("HR", 21),
    ("HU", 28),
    ("IE", 22),
    ("IS", 26),
    ("IT", 27),
    ("LI", 21),
    ("LT", 20),
    ("LU", 20),
    ("LV", 21),
    ("MC", 27),
    ("MT", 31),
    ("NL", 18),
    ("NO", 15),
    ("PL", 28),
    ("PT", 25),
    ("RO", 24),
    ("SE", 24),
    ("SI", 19),
    ("SK", 24),
    ("SM", 27),
];

const PLACEHOLDER_STARTS: &[char] = &['$', '<', '{', '%', '(', '[', '*'];
const PLACEHOLDER_EXACT: &[&str] = &[
    "null",
    "undefined",
    "none",
    "nil",
    "true",
    "false",
    "password",
    "passwd",
    "secret",
    "token",
    "string",
];
const PLACEHOLDER_CONTAINS: &[&str] = &[
    "changeme",
    "placeholder",
    "redacted",
    "example",
    "dummy",
    "xxxxxx",
    "......",
    "yourpassword",
    "your_password",
    "your-password",
];

pub fn placeholder_like(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    let first = value.chars().next();
    first.is_none()
        || first.is_some_and(|ch| PLACEHOLDER_STARTS.contains(&ch))
        || value.chars().all(|ch| Some(ch) == first)
        || PLACEHOLDER_EXACT.contains(&lowered.as_str())
        || PLACEHOLDER_CONTAINS
            .iter()
            .any(|word| lowered.contains(word))
}

pub fn ascending_run(value: &str, length: usize) -> bool {
    let bytes = value.as_bytes();
    let mut run = 1;
    for pair in bytes.windows(2) {
        run = if pair[1] == pair[0].wrapping_add(1) {
            run + 1
        } else {
            1
        };
        if run >= length {
            return true;
        }
    }
    false
}

pub fn luhn_valid(digits: &str) -> bool {
    let sum = digits
        .bytes()
        .rev()
        .enumerate()
        .try_fold(0u32, |sum, (index, byte)| {
            let digit = u32::from(byte.checked_sub(b'0').filter(|value| *value < 10)?);
            let doubled = digit * 2;
            let value = match (index % 2, doubled) {
                (1, twice) if twice > 9 => twice - 9,
                (1, twice) => twice,
                _ => digit,
            };
            Some(sum + value)
        });
    digits.len() >= 2 && sum.is_some_and(|total| total.is_multiple_of(10))
}

pub fn iban_valid(compact: &str) -> bool {
    if compact.len() < 5 || !compact.is_ascii() {
        return false;
    }
    let (head, tail) = compact.split_at(4);
    let remainder = tail
        .chars()
        .chain(head.chars())
        .try_fold(0u32, |remainder, symbol| {
            let value = symbol.to_digit(36)?;
            let scale = if value >= 10 { 100 } else { 10 };
            Some((remainder * scale + value) % 97)
        });
    remainder == Some(1)
}

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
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

pub fn token_checksum_ok(body: &str, entropy_length: usize) -> bool {
    if !body.is_ascii() || body.len() <= entropy_length {
        return false;
    }
    let (entropy, checksum) = body.split_at(entropy_length);
    base62_padded(crc32(entropy.as_bytes()), checksum.len()) == checksum
}

pub fn shannon_entropy(token: &str) -> f64 {
    let mut counts = [0u32; 256];
    for byte in token.bytes() {
        counts[usize::from(byte)] += 1;
    }
    let total = f64::from(u32::try_from(token.len()).unwrap_or(u32::MAX));
    if total == 0.0 {
        return 0.0;
    }
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let share = f64::from(*count) / total;
            -share * share.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luhn_accepts_a_known_valid_number_and_rejects_a_changed_digit() {
        assert!(luhn_valid("79927398713"));
        assert!(!luhn_valid("79927398714"));
        assert!(!luhn_valid("7992739871x"));
        assert!(!luhn_valid("0"));
    }

    #[test]
    fn iban_mod_97_accepts_the_published_examples_and_rejects_a_changed_digit() {
        assert!(iban_valid("GB82WEST12345698765432"));
        assert!(iban_valid("DE89370400440532013000"));
        assert!(!iban_valid("GB82WEST12345698765433"));
        assert!(!iban_valid("GB82"));
    }

    #[test]
    fn placeholders_are_recognised_by_start_word_or_repetition() {
        for placeholder in [
            "$SECRET",
            "<token>",
            "{{ vault }}",
            "********",
            "",
            "NULL",
            "Password",
            "use-changeme-now",
        ] {
            assert!(placeholder_like(placeholder), "{placeholder}");
        }
        assert!(!placeholder_like("Zq81xLmPt0"));
    }

    #[test]
    fn an_alphabet_constant_has_an_ascending_run_and_a_random_key_does_not() {
        assert!(ascending_run("xxABCDEFGHxx", 8));
        assert!(ascending_run("0123456789", 8));
        assert!(!ascending_run("aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF", 8));
        assert!(!ascending_run("a", 8));
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn base62_pads_to_the_requested_width() {
        assert_eq!(base62_padded(0, 6), "000000");
        assert_eq!(base62_padded(61, 3), "00z");
        assert_eq!(base62_padded(62, 3), "010");
    }

    #[test]
    fn a_token_checksum_validates_and_a_flipped_character_breaks_it() {
        let entropy = "abcdefghijklmnopqrstuvwxyz0123";
        let body = format!("{entropy}{}", base62_padded(crc32(entropy.as_bytes()), 6));
        assert!(token_checksum_ok(&body, 30));
        let flipped = body.replacen('a', "b", 1);
        assert!(!token_checksum_ok(&flipped, 30));
        assert!(!token_checksum_ok("short", 30));
    }

    #[test]
    fn entropy_separates_a_repeated_run_from_a_varied_one() {
        assert!(shannon_entropy("aaaaaaaaaaaaaaaa") < 0.01);
        assert!(shannon_entropy("aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF") > 4.5);
        assert_eq!(shannon_entropy(""), 0.0);
    }
}
