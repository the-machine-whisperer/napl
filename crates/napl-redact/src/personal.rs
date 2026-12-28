use crate::check::{iban_valid, luhn_valid, IBAN_LENGTHS};
use crate::engine::{needing, spec, Edge, Needs, Spec};
use crate::hit::{Hit, Tier};
use crate::seen;
use regex::Regex;
use std::sync::OnceLock;

const MIN_PHONE_DIGITS: usize = 8;
const MAX_PHONE_DIGITS: usize = 15;
const PLACEHOLDER_NAMES: &[&str] = &[
    "true",
    "false",
    "null",
    "none",
    "nil",
    "string",
    "str",
    "user",
    "username",
    "example",
    "required",
    "optional",
    "changeme",
    "undefined",
    "unknown",
];

fn digits_of(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

fn phone_digit_count_fits(text: &str, start: usize, end: usize) -> bool {
    (MIN_PHONE_DIGITS..=MAX_PHONE_DIGITS).contains(&digits_of(&text[start..end]).len())
}

fn card_prefix_fits(digits: &str) -> bool {
    let two = digits.get(..2).unwrap_or_default();
    let four = digits.get(..4).unwrap_or_default();
    match digits.len() {
        13 => digits.starts_with('4'),
        14 => ["30", "36", "38"].contains(&two),
        15 => ["34", "37"].contains(&two),
        16 => {
            digits.starts_with('4')
                || ("51".."56").contains(&two)
                || ("2221"..="2720").contains(&four)
                || four == "6011"
                || two == "65"
                || two == "35"
        }
        17..=19 => digits.starts_with('4') || four == "6011" || two == "65" || two == "35",
        _ => false,
    }
}

fn card_number_holds(text: &str, start: usize, end: usize) -> bool {
    let digits = digits_of(&text[start..end]);
    (13..=19).contains(&digits.len()) && card_prefix_fits(&digits) && luhn_valid(&digits)
}

fn not_a_code_host_login(text: &str, start: usize, end: usize) -> bool {
    text[start..end]
        .split('@')
        .next()
        .is_some_and(|local| !local.eq_ignore_ascii_case("git"))
}

fn real_looking_name(text: &str, start: usize, end: usize) -> bool {
    let value = &text[start..end];
    !PLACEHOLDER_NAMES.contains(&value.to_ascii_lowercase().as_str())
        && !value.chars().any(char::is_whitespace)
}

pub const SPECS: &[Spec] = &[
    Spec {
        needs: Needs::Check(seen::address),
        accept: not_a_code_host_login,
        ..spec(
            "email",
            Tier::Pii,
            r"[A-Za-z0-9][A-Za-z0-9._%+-]*@[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*\.[A-Za-z]{2,}",
            Edge::Open,
            Edge::Word,
        )
    },
    Spec {
        needs: Needs::Check(seen::plus_digits),
        accept: phone_digit_count_fits,
        ..spec(
            "phone-international",
            Tier::Pii,
            r"\+[0-9]+(?:[ .-]?\(?[0-9]+\)?){0,5}",
            Edge::Word,
            Edge::Word,
        )
    },
    needing(
        Needs::Check(seen::grouped_phone),
        spec(
            "phone-us",
            Tier::Pii,
            r"\(?[0-9]{3}\)[ .-]?[0-9]{3}[ .-][0-9]{4}|[0-9]{3}-[0-9]{3}-[0-9]{4}",
            Edge::Url,
            Edge::Url,
        ),
    ),
    Spec {
        needs: Needs::Check(seen::card_digits),
        accept: card_number_holds,
        ..spec(
            "payment-card",
            Tier::Pii,
            r"[0-9]{4}[ -][0-9]{6}[ -][0-9]{5}|[0-9]{4}(?:[ -][0-9]{4}){3}(?:[ -][0-9]{1,3})?|[0-9]{13,19}",
            Edge::Url,
            Edge::Url,
        )
    },
    needing(
        Needs::AnyOf(&["/home/", "/Users/", ":\\Users\\"]),
        spec(
            "home-path",
            Tier::Pii,
            r"(?:/home|/Users)/[A-Za-z0-9._-]+|[A-Za-z]:\\Users\\[A-Za-z0-9._-]+",
            Edge::Url,
            Edge::Open,
        ),
    ),
    Spec {
        groups: &[1, 2, 3],
        needs: Needs::Check(seen::username_assignment),
        accept: real_looking_name,
        ..spec(
            "username-field",
            Tier::Pii,
            r#"(?im)(?:^|[^A-Za-z0-9_.-])(?:user_?name|login|user_?id|account_?name)["']?[ \t]*[:=][ \t]*(?:"([^"\r\n]{3,64})"|'([^'\r\n]{3,64})'|([A-Za-z0-9._@-]{3,64}))"#,
            Edge::Open,
            Edge::Open,
        )
    },
];

fn iban_anchor() -> &'static Regex {
    static ANCHOR: OnceLock<Regex> = OnceLock::new();
    ANCHOR.get_or_init(|| Regex::new("[A-Z]{2}[0-9]{2}").expect("the IBAN anchor compiles"))
}

fn iban_at(text: &str, start: usize) -> Option<Hit> {
    let bytes = text.as_bytes();
    let preceded = start > 0
        && bytes
            .get(start - 1)
            .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    if preceded {
        return None;
    }
    let country = text.get(start..start + 2)?;
    let (_, needed) = IBAN_LENGTHS.iter().find(|(code, _)| *code == country)?;
    let spaced = bytes.get(start + 4) == Some(&b' ');
    let mut compact = String::new();
    let mut cursor = start;
    while compact.len() < *needed {
        if spaced && !compact.is_empty() && compact.len().is_multiple_of(4) {
            if bytes.get(cursor) != Some(&b' ') {
                return None;
            }
            cursor += 1;
        }
        let byte = *bytes.get(cursor)?;
        if !(byte.is_ascii_digit() || byte.is_ascii_uppercase()) {
            return None;
        }
        compact.push(char::from(byte));
        cursor += 1;
    }
    if bytes.get(cursor).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    iban_valid(&compact).then_some(Hit {
        start,
        end: cursor,
        tier: Tier::Pii,
        rule: "iban",
    })
}

pub fn iban_hits(text: &str) -> Vec<Hit> {
    iban_anchor()
        .find_iter(text)
        .filter_map(|anchor| iban_at(text, anchor.start()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_needs_a_known_prefix_a_length_and_a_luhn_sum() {
        let valid = format!("{}{}", "411111111111", "1111");
        assert!(card_number_holds(&valid, 0, valid.len()));
        let broken = format!("{}{}", "411111111111", "1112");
        assert!(!card_number_holds(&broken, 0, broken.len()));
        let unknown_prefix = format!("{}{}", "911111111111", "1115");
        assert!(!card_number_holds(&unknown_prefix, 0, unknown_prefix.len()));
    }

    #[test]
    fn an_iban_is_found_compact_and_in_groups_of_four_and_a_wrong_check_is_not() {
        let compact = "pay DE89370400440532013000 now";
        let hits = iban_hits(compact);
        assert_eq!((hits[0].start, hits[0].end), (4, 26));
        let spaced = "IBAN: GB82 WEST 1234 5698 7654 32.";
        let hits = iban_hits(spaced);
        assert_eq!(
            &spaced[hits[0].start..hits[0].end],
            "GB82 WEST 1234 5698 7654 32"
        );
        assert!(iban_hits("DE89370400440532013001").is_empty());
        assert!(iban_hits("xDE89370400440532013000").is_empty());
        assert!(iban_hits("DE893704004405320130000").is_empty());
    }

    #[test]
    fn placeholder_names_are_not_real_looking() {
        assert!(!real_looking_name("required", 0, 8));
        assert!(!real_looking_name("two words", 0, 9));
        assert!(real_looking_name("mallory", 0, 7));
    }
}
