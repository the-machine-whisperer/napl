use super::checks::{
    base62_alphabet, iban_check_digits, iban_valid, is_base62, luhn_check_digit, luhn_valid,
    token_checksum,
};
use super::rng::Rng;

const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGITS: &[u8] = b"0123456789";
const HEX: &[u8] = b"0123456789abcdef";
const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const UPPER_DIGIT: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const LOWER_DIGIT: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";

const MAX_RUN: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charset {
    Digits,
    Hex,
    Lower,
    Upper,
    Alpha,
    Alnum,
    UpperDigit,
    LowerDigit,
    B64,
    B64Url,
}

impl Charset {
    fn parse(name: &str) -> Option<Charset> {
        match name {
            "digits" => Some(Charset::Digits),
            "hex" => Some(Charset::Hex),
            "lower" => Some(Charset::Lower),
            "upper" => Some(Charset::Upper),
            "alpha" => Some(Charset::Alpha),
            "alnum" => Some(Charset::Alnum),
            "updigit" => Some(Charset::UpperDigit),
            "lowdigit" => Some(Charset::LowerDigit),
            "b64" => Some(Charset::B64),
            "b64url" => Some(Charset::B64Url),
            _ => None,
        }
    }

    fn alphabet(self) -> &'static [u8] {
        match self {
            Charset::Digits => DIGITS,
            Charset::Hex => HEX,
            Charset::Lower => LOWER,
            Charset::Upper => UPPER,
            Charset::Alpha => ALPHA,
            Charset::Alnum => base62_alphabet(),
            Charset::UpperDigit => UPPER_DIGIT,
            Charset::LowerDigit => LOWER_DIGIT,
            Charset::B64 => B64,
            Charset::B64Url => B64_URL,
        }
    }

    fn contains(self, byte: u8) -> bool {
        match self {
            Charset::Digits => byte.is_ascii_digit(),
            Charset::Hex => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
            Charset::Lower => byte.is_ascii_lowercase(),
            Charset::Upper => byte.is_ascii_uppercase(),
            Charset::Alpha => byte.is_ascii_alphabetic(),
            Charset::Alnum => is_base62(byte),
            Charset::UpperDigit => byte.is_ascii_digit() || byte.is_ascii_uppercase(),
            Charset::LowerDigit => byte.is_ascii_digit() || byte.is_ascii_lowercase(),
            Charset::B64 => is_base62(byte) || byte == b'+' || byte == b'/',
            Charset::B64Url => is_base62(byte) || byte == b'_' || byte == b'-',
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Visa,
    Mastercard,
    Amex,
}

impl Network {
    fn parse(name: &str) -> Option<Network> {
        match name {
            "visa" => Some(Network::Visa),
            "mc" => Some(Network::Mastercard),
            "amex" => Some(Network::Amex),
            _ => None,
        }
    }

    fn length(self) -> usize {
        match self {
            Network::Visa | Network::Mastercard => 16,
            Network::Amex => 15,
        }
    }

    fn groups(self, spaced: bool) -> Vec<usize> {
        match (self, spaced) {
            (_, false) => vec![self.length()],
            (Network::Amex, true) => vec![4, 6, 5],
            (_, true) => vec![4, 4, 4, 4],
        }
    }

    fn prefix_fits(self, digits: &str) -> bool {
        match self {
            Network::Visa => digits.starts_with('4'),
            Network::Mastercard => ["51", "52", "53", "54", "55"]
                .iter()
                .any(|prefix| digits.starts_with(prefix)),
            Network::Amex => digits.starts_with("34") || digits.starts_with("37"),
        }
    }

    fn generate_prefix(self, rng: &mut Rng) -> String {
        match self {
            Network::Visa => "4".to_string(),
            Network::Mastercard => format!("5{}", rng.between(1, 5)),
            Network::Amex => ["34", "37"][rng.below(2)].to_string(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct IbanCountry {
    code: &'static str,
    parts: &'static [(char, usize)],
}

const IBAN_COUNTRIES: &[IbanCountry] = &[
    IbanCountry {
        code: "DE",
        parts: &[('n', 18)],
    },
    IbanCountry {
        code: "GB",
        parts: &[('a', 4), ('n', 14)],
    },
    IbanCountry {
        code: "FR",
        parts: &[('n', 10), ('c', 11), ('n', 2)],
    },
    IbanCountry {
        code: "ES",
        parts: &[('n', 20)],
    },
    IbanCountry {
        code: "NL",
        parts: &[('a', 4), ('n', 10)],
    },
];

impl IbanCountry {
    fn find(code: &str) -> Option<&'static IbanCountry> {
        IBAN_COUNTRIES.iter().find(|country| country.code == code)
    }

    fn basic_length(&self) -> usize {
        self.parts.iter().map(|(_, length)| length).sum()
    }

    fn generate_basic_number(&self, rng: &mut Rng) -> String {
        let mut basic = String::new();
        for (kind, length) in self.parts {
            let alphabet = part_alphabet(*kind);
            for _ in 0..*length {
                basic.push(char::from(alphabet[rng.below(alphabet.len())]));
            }
        }
        basic
    }

    fn structure_fits(&self, basic: &str) -> bool {
        let mut rest = basic.bytes();
        self.parts.iter().all(|(kind, length)| {
            rest.by_ref()
                .take(*length)
                .filter(|byte| part_alphabet(*kind).contains(byte))
                .count()
                == *length
        })
    }
}

fn part_alphabet(kind: char) -> &'static [u8] {
    match kind {
        'n' => DIGITS,
        'a' => UPPER,
        _ => UPPER_DIGIT,
    }
}

fn group_by_four(compact: &str) -> String {
    compact
        .as_bytes()
        .chunks(4)
        .map(|chunk| chunk.iter().copied().map(char::from).collect::<String>())
        .collect::<Vec<String>>()
        .join(" ")
}

#[derive(Debug, PartialEq, Eq)]
pub enum Hole {
    Run {
        set: Charset,
        min: usize,
        max: usize,
    },
    Pick(Vec<String>),
    Card {
        network: Network,
        spaced: bool,
    },
    NonLuhn(usize),
    Iban {
        country: &'static IbanCountry,
        spaced: bool,
    },
    TokenCrc(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Segment {
    Lit(String),
    Hole(Hole),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Template {
    segments: Vec<Segment>,
}

enum Parsed {
    Literal(String),
    Hole(Hole),
}

fn parse_count(text: &str) -> Result<usize, String> {
    text.parse::<usize>()
        .map_err(|_| format!("`{text}` is not a count"))
}

fn parse_range(text: &str) -> Result<(usize, usize), String> {
    let (min, max) = match text.split_once('-') {
        Some((low, high)) => (parse_count(low)?, parse_count(high)?),
        None => {
            let exact = parse_count(text)?;
            (exact, exact)
        }
    };
    if min == 0 || min > max || max > MAX_RUN {
        return Err(format!("`{text}` is not a range inside 1..={MAX_RUN}"));
    }
    Ok((min, max))
}

fn parse_spaced(flag: Option<&&str>) -> Result<bool, String> {
    match flag {
        None => Ok(false),
        Some(&"spaced") => Ok(true),
        Some(other) => Err(format!("unknown layout `{other}`")),
    }
}

fn parse_hole(spec: &str) -> Result<Parsed, String> {
    let parts: Vec<&str> = spec.split(':').collect();
    let name = parts[0];
    let args = &parts[1..];
    if let Some(set) = Charset::parse(name) {
        return match args {
            [range] => {
                let (min, max) = parse_range(range)?;
                Ok(Parsed::Hole(Hole::Run { set, min, max }))
            }
            _ => Err(format!("`{name}` takes one length argument")),
        };
    }
    match (name, args) {
        ("lit", [text]) if !text.is_empty() => Ok(Parsed::Literal((*text).to_string())),
        ("pick", [options]) => {
            let choices: Vec<String> = options.split(',').map(str::to_string).collect();
            if choices.iter().any(String::is_empty) {
                return Err("`pick` has an empty choice".to_string());
            }
            Ok(Parsed::Hole(Hole::Pick(choices)))
        }
        ("card", [network, layout @ ..]) if layout.len() <= 1 => {
            let network = Network::parse(network)
                .ok_or_else(|| format!("unknown card network `{network}`"))?;
            Ok(Parsed::Hole(Hole::Card {
                network,
                spaced: parse_spaced(layout.first())?,
            }))
        }
        ("nonluhn", [length]) => {
            let length = parse_count(length)?;
            if !(2..=MAX_RUN).contains(&length) {
                return Err(format!("`nonluhn` length {length} is out of range"));
            }
            Ok(Parsed::Hole(Hole::NonLuhn(length)))
        }
        ("iban", [code, layout @ ..]) if layout.len() <= 1 => {
            let country =
                IbanCountry::find(code).ok_or_else(|| format!("unknown IBAN country `{code}`"))?;
            Ok(Parsed::Hole(Hole::Iban {
                country,
                spaced: parse_spaced(layout.first())?,
            }))
        }
        ("tokencrc", [length]) => {
            let length = parse_count(length)?;
            if !(1..=MAX_RUN).contains(&length) {
                return Err(format!("`tokencrc` length {length} is out of range"));
            }
            Ok(Parsed::Hole(Hole::TokenCrc(length)))
        }
        _ => Err(format!("unknown or malformed placeholder `{{{spec}}}`")),
    }
}

fn push_random(out: &mut String, alphabet: &[u8], count: usize, rng: &mut Rng) {
    for _ in 0..count {
        out.push(char::from(alphabet[rng.below(alphabet.len())]));
    }
}

fn digits_group_fits(bytes: &[u8], start: usize, count: usize) -> bool {
    bytes
        .get(start..start + count)
        .is_some_and(|slice| slice.iter().all(u8::is_ascii_digit))
}

impl Hole {
    pub fn kind(&self) -> Option<&'static str> {
        match self {
            Hole::Card { .. } => Some("luhn"),
            Hole::Iban { .. } => Some("iban"),
            Hole::TokenCrc(_) => Some("crc32"),
            Hole::Run { .. } | Hole::Pick(_) | Hole::NonLuhn(_) => None,
        }
    }

    fn generate(&self, rng: &mut Rng, out: &mut String) {
        match self {
            Hole::Run { set, min, max } => {
                let count = rng.between(*min, *max);
                push_random(out, set.alphabet(), count, rng);
            }
            Hole::Pick(choices) => out.push_str(&choices[rng.below(choices.len())]),
            Hole::Card { network, spaced } => out.push_str(&generate_card(*network, *spaced, rng)),
            Hole::NonLuhn(length) => out.push_str(&generate_non_luhn(*length, rng)),
            Hole::Iban { country, spaced } => out.push_str(&generate_iban(country, *spaced, rng)),
            Hole::TokenCrc(length) => {
                let mut entropy = String::new();
                push_random(&mut entropy, base62_alphabet(), *length, rng);
                let checksum = token_checksum(&entropy);
                out.push_str(&entropy);
                out.push_str(&checksum);
            }
        }
    }

    fn ends(&self, text: &str, pos: usize) -> Vec<usize> {
        let bytes = text.as_bytes();
        match self {
            Hole::Run { set, min, max } => {
                let limit = (*max).min(bytes.len().saturating_sub(pos));
                let run = bytes[pos.min(bytes.len())..]
                    .iter()
                    .take(limit)
                    .take_while(|byte| set.contains(**byte))
                    .count();
                if run < *min {
                    return Vec::new();
                }
                (*min..=run).rev().map(|length| pos + length).collect()
            }
            Hole::Pick(choices) => {
                let mut ends: Vec<usize> = choices
                    .iter()
                    .filter(|choice| {
                        text.get(pos..)
                            .is_some_and(|rest| rest.starts_with(choice.as_str()))
                    })
                    .map(|choice| pos + choice.len())
                    .collect();
                ends.sort_unstable_by(|left, right| right.cmp(left));
                ends
            }
            Hole::Card { network, spaced } => {
                card_end(*network, *spaced, text, pos).into_iter().collect()
            }
            Hole::NonLuhn(length) => match text.get(pos..pos + length) {
                Some(slice)
                    if slice.bytes().all(|byte| byte.is_ascii_digit()) && !luhn_valid(slice) =>
                {
                    vec![pos + length]
                }
                _ => Vec::new(),
            },
            Hole::Iban { country, spaced } => {
                iban_end(country, *spaced, text, pos).into_iter().collect()
            }
            Hole::TokenCrc(length) => match text.get(pos..pos + length + 6) {
                Some(slice)
                    if slice.bytes().all(is_base62)
                        && token_checksum(&slice[..*length]) == slice[*length..] =>
                {
                    vec![pos + length + 6]
                }
                _ => Vec::new(),
            },
        }
    }
}

fn generate_card(network: Network, spaced: bool, rng: &mut Rng) -> String {
    let mut body = network.generate_prefix(rng);
    let remaining = network.length() - 1 - body.len();
    push_random(&mut body, DIGITS, remaining, rng);
    let digits = format!("{body}{}", luhn_check_digit(&body));
    let mut out = String::new();
    let mut offset = 0;
    for (index, group) in network.groups(spaced).into_iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        out.push_str(&digits[offset..offset + group]);
        offset += group;
    }
    out
}

fn generate_non_luhn(length: usize, rng: &mut Rng) -> String {
    let mut digits = String::new();
    push_random(&mut digits, DIGITS, length, rng);
    if !luhn_valid(&digits) {
        return digits;
    }
    let last = digits
        .pop()
        .and_then(|digit| digit.to_digit(10))
        .unwrap_or(0);
    digits.push(char::from_digit((last + 1) % 10, 10).unwrap_or('0'));
    digits
}

fn generate_iban(country: &IbanCountry, spaced: bool, rng: &mut Rng) -> String {
    let basic = country.generate_basic_number(rng);
    let check = iban_check_digits(country.code, &basic).unwrap_or_else(|| "00".to_string());
    let compact = format!("{}{check}{basic}", country.code);
    if spaced {
        group_by_four(&compact)
    } else {
        compact
    }
}

fn card_end(network: Network, spaced: bool, text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if pos > 0 && bytes.get(pos - 1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let mut digits = String::new();
    let mut cursor = pos;
    for (index, group) in network.groups(spaced).into_iter().enumerate() {
        if index > 0 {
            if bytes.get(cursor) != Some(&b' ') {
                return None;
            }
            cursor += 1;
        }
        if !digits_group_fits(bytes, cursor, group) {
            return None;
        }
        digits.push_str(&text[cursor..cursor + group]);
        cursor += group;
    }
    if bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    (network.prefix_fits(&digits) && luhn_valid(&digits)).then_some(cursor)
}

fn iban_end(country: &IbanCountry, spaced: bool, text: &str, pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if pos > 0 && bytes.get(pos - 1).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let total = 4 + country.basic_length();
    let mut compact = String::new();
    let mut cursor = pos;
    while compact.len() < total {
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
    let fits = compact.starts_with(country.code)
        && country.structure_fits(&compact[4..])
        && iban_valid(&compact);
    fits.then_some(cursor)
}

fn match_segments(
    segments: &[Segment],
    text: &str,
    pos: usize,
    required_end: Option<usize>,
    tally: &mut Vec<&'static str>,
) -> Option<usize> {
    match segments.split_first() {
        None => required_end.is_none_or(|end| end == pos).then_some(pos),
        Some((Segment::Lit(literal), rest)) => {
            if text.get(pos..)?.starts_with(literal.as_str()) {
                match_segments(rest, text, pos + literal.len(), required_end, tally)
            } else {
                None
            }
        }
        Some((Segment::Hole(hole), rest)) => {
            for end in hole.ends(text, pos) {
                let mark = tally.len();
                if let Some(finish) = match_segments(rest, text, end, required_end, tally) {
                    tally.extend(hole.kind());
                    return Some(finish);
                }
                tally.truncate(mark);
            }
            None
        }
    }
}

impl Template {
    pub fn parse(source: &str) -> Result<Template, String> {
        let mut segments = Vec::new();
        let mut literal = String::new();
        let mut chars = source.chars().peekable();
        while let Some(current) = chars.next() {
            match current {
                '{' if chars.peek() == Some(&'{') => {
                    chars.next();
                    literal.push('{');
                }
                '}' if chars.peek() == Some(&'}') => {
                    chars.next();
                    literal.push('}');
                }
                '}' => return Err("unmatched `}`, write `}}` for a literal brace".to_string()),
                '{' => {
                    let mut spec = String::new();
                    loop {
                        match chars.next() {
                            Some('}') => break,
                            Some('{') | None => return Err("unterminated placeholder".to_string()),
                            Some(other) => spec.push(other),
                        }
                    }
                    match parse_hole(&spec)? {
                        Parsed::Literal(text) => literal.push_str(&text),
                        Parsed::Hole(hole) => {
                            if !literal.is_empty() {
                                segments.push(Segment::Lit(std::mem::take(&mut literal)));
                            }
                            segments.push(Segment::Hole(hole));
                        }
                    }
                }
                other => literal.push(other),
            }
        }
        if !literal.is_empty() {
            segments.push(Segment::Lit(literal));
        }
        if segments.is_empty() {
            return Err("empty template".to_string());
        }
        Ok(Template { segments })
    }

    pub fn generate(&self, rng: &mut Rng) -> String {
        let mut out = String::new();
        for segment in &self.segments {
            match segment {
                Segment::Lit(literal) => out.push_str(literal),
                Segment::Hole(hole) => hole.generate(rng, &mut out),
            }
        }
        out
    }

    pub fn full_match(&self, text: &str) -> Option<Vec<&'static str>> {
        let mut tally = Vec::new();
        match_segments(&self.segments, text, 0, Some(text.len()), &mut tally).map(|_| tally)
    }

    pub fn find_all(&self, text: &str) -> Vec<(usize, usize)> {
        let first_byte = match self.segments.first() {
            Some(Segment::Lit(literal)) => literal.bytes().next(),
            _ => None,
        };
        let mut found = Vec::new();
        let mut resume = 0;
        for (pos, _) in text.char_indices() {
            if pos < resume || first_byte.is_some_and(|byte| text.as_bytes()[pos] != byte) {
                continue;
            }
            let mut tally = Vec::new();
            if let Some(end) = match_segments(&self.segments, text, pos, None, &mut tally) {
                found.push((pos, end));
                resume = end;
            }
        }
        found
    }

    pub fn is_found_in(&self, text: &str) -> bool {
        !self.find_all(text).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(source: &str) -> Template {
        Template::parse(source).unwrap()
    }

    fn sample(source: &str, seed: u64) -> String {
        template(source).generate(&mut Rng::new(seed))
    }

    #[test]
    fn a_literal_only_template_generates_and_matches_itself() {
        let t = template("plain text");
        assert_eq!(t.generate(&mut Rng::new(1)), "plain text");
        assert!(t.full_match("plain text").is_some());
        assert!(t.full_match("plain texts").is_none());
    }

    #[test]
    fn doubled_braces_are_literal_braces() {
        let t = template("{{\"k\": \"{digits:3}\"}}");
        let text = t.generate(&mut Rng::new(2));
        assert!(text.starts_with("{\"k\": \"") && text.ends_with("\"}"));
        assert!(t.full_match(&text).is_some());
    }

    #[test]
    fn malformed_templates_are_rejected_with_a_reason() {
        for bad in [
            "",
            "{",
            "}",
            "a}b",
            "{digits}",
            "{digits:0}",
            "{digits:5-2}",
            "{nope:3}",
            "{pick:a,,b}",
            "{card:visa:wide}",
            "{iban:XX}",
            "{lit:}",
            "{digits:3",
            "{a{b}",
        ] {
            assert!(Template::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn runs_generate_within_their_range_and_charset() {
        for seed in 0..40 {
            let text = sample("{upper:3-6}", seed);
            assert!((3..=6).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_uppercase()));
        }
    }

    #[test]
    fn every_charset_round_trips_through_generate_and_full_match() {
        for name in [
            "digits", "hex", "lower", "upper", "alpha", "alnum", "updigit", "lowdigit", "b64",
            "b64url",
        ] {
            let source = format!("x{{{name}:12-20}}y");
            for seed in 0..25 {
                let text = sample(&source, seed);
                assert!(
                    template(&source).full_match(&text).is_some(),
                    "{name} {text}"
                );
            }
        }
    }

    #[test]
    fn a_run_backtracks_when_a_later_literal_needs_a_character_the_run_could_take() {
        let t = template("{lower:1-6}a");
        assert!(t.full_match("bcdea").is_some());
        assert!(t.full_match("aaaa").is_some());
        assert!(t.full_match("bcde").is_none());
    }

    #[test]
    fn pick_chooses_among_its_options_and_matches_each() {
        let t = template("v-{pick:8,9,ab}");
        let seen: std::collections::HashSet<String> = (0..60)
            .map(|seed| t.generate(&mut Rng::new(seed)))
            .collect();
        assert_eq!(seen.len(), 3);
        assert!(t.full_match("v-ab").is_some() && t.full_match("v-c").is_none());
    }

    #[test]
    fn lit_keeps_its_text_but_splits_the_source_literal() {
        let t = template("-----BEGIN {lit:RSA} KEY-----");
        assert_eq!(t.generate(&mut Rng::new(1)), "-----BEGIN RSA KEY-----");
    }

    #[test]
    fn cards_are_luhn_valid_and_have_the_network_shape() {
        for (source, length) in [
            ("{card:visa}", 16),
            ("{card:mc}", 16),
            ("{card:amex}", 15),
            ("{card:visa:spaced}", 19),
            ("{card:amex:spaced}", 17),
        ] {
            for seed in 0..30 {
                let text = sample(source, seed);
                assert_eq!(text.len(), length, "{source} {text}");
                let t = template(source);
                assert_eq!(t.full_match(&text), Some(vec!["luhn"]));
                let digits: String = text.chars().filter(char::is_ascii_digit).collect();
                assert!(luhn_valid(&digits));
            }
        }
    }

    #[test]
    fn a_card_with_a_broken_check_digit_does_not_match() {
        let t = template("{card:visa}");
        let text = sample("{card:visa}", 5);
        let last = text.chars().last().and_then(|c| c.to_digit(10)).unwrap();
        let broken = format!("{}{}", &text[..text.len() - 1], (last + 1) % 10);
        assert!(t.full_match(&text).is_some());
        assert!(t.full_match(&broken).is_none());
    }

    #[test]
    fn a_card_needs_digit_boundaries_on_both_sides() {
        let t = template("{card:visa}");
        let text = sample("{card:visa}", 9);
        assert!(!t.is_found_in(&format!("7{text}")));
        assert!(!t.is_found_in(&format!("{text}7")));
        assert!(t.is_found_in(&format!("pay {text}.")));
    }

    #[test]
    fn non_luhn_numbers_are_digits_that_fail_the_check() {
        for seed in 0..80 {
            let text = sample("{nonluhn:16}", seed);
            assert_eq!(text.len(), 16);
            assert!(!luhn_valid(&text));
            assert!(template("{nonluhn:16}").full_match(&text).is_some());
        }
    }

    #[test]
    fn ibans_pass_mod_97_in_every_supported_country_and_layout() {
        for country in ["DE", "GB", "FR", "ES", "NL"] {
            for layout in ["", ":spaced"] {
                let source = format!("{{iban:{country}{layout}}}");
                for seed in 0..30 {
                    let text = sample(&source, seed);
                    let compact: String = text.chars().filter(|c| *c != ' ').collect();
                    assert!(iban_valid(&compact), "{source} {text}");
                    assert_eq!(template(&source).full_match(&text), Some(vec!["iban"]));
                }
            }
        }
    }

    #[test]
    fn an_iban_with_a_wrong_check_pair_does_not_match() {
        let text = sample("{iban:DE}", 4);
        let flipped = if &text[2..4] == "00" { "01" } else { "00" };
        assert!(template("{iban:DE}")
            .full_match(&format!("{}{flipped}{}", &text[..2], &text[4..]))
            .is_none());
    }

    #[test]
    fn token_checksums_validate_and_a_flipped_character_breaks_them() {
        let t = template("tok_{tokencrc:30}");
        for seed in 0..30 {
            let text = sample("tok_{tokencrc:30}", seed);
            assert_eq!(text.len(), 40);
            assert_eq!(t.full_match(&text), Some(vec!["crc32"]));
        }
        let text = sample("tok_{tokencrc:30}", 3);
        let byte = text.as_bytes()[10];
        let swapped = if byte == b'A' { 'B' } else { 'A' };
        let broken = format!("{}{swapped}{}", &text[..10], &text[11..]);
        assert!(t.full_match(&broken).is_none());
    }

    #[test]
    fn find_all_reports_non_overlapping_spans_left_to_right() {
        let t = template("id-{digits:3}");
        assert_eq!(t.find_all("a id-123 b id-4567 c"), vec![(2, 8), (11, 17)]);
        assert!(t.find_all("id-12").is_empty());
    }

    #[test]
    fn find_all_handles_non_ascii_text() {
        let t = template("k={lower:2-4}");
        assert_eq!(
            t.find_all("caf\u{e9} k=ab \u{4e2d} k=cd"),
            vec![(6, 10), (15, 19)]
        );
    }

    #[test]
    fn the_same_seed_generates_the_same_text() {
        let source = "a{alnum:8}-{card:visa}-{iban:GB:spaced}-{tokencrc:30}";
        assert_eq!(sample(source, 77), sample(source, 77));
        assert_ne!(sample(source, 77), sample(source, 78));
    }
}
