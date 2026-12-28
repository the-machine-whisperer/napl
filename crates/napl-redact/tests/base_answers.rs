use napl_redact::check::{base62_padded, crc32};
use napl_redact::scan::rule_names;
use napl_redact::{deny_matches, redact, scan, RedactConfig};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write;
use std::path::PathBuf;

const ANSWERS: &str = include_str!("base_answers.txt");
const BATCH: usize = 200;
const MIXED_TEXTS: usize = 600;
const PER_TEMPLATE: usize = 3;
const LONG_OF: usize = 40;
const LONG_TEXTS: usize = 12;
const PIECES_AT_MOST: u64 = 14;

struct Stream(u64);

impl Stream {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[usize::try_from(self.below(from.len() as u64)).unwrap()]
    }

    fn run(&mut self, alphabet: &str, length: usize) -> String {
        let chars: Vec<char> = alphabet.chars().collect();
        (0..length)
            .map(|_| chars[usize::try_from(self.below(chars.len() as u64)).unwrap()])
            .collect()
    }
}

const DIGITS: &str = "0123456789";
const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";

fn alphabet(name: &str) -> String {
    let alpha = format!("{UPPER}{LOWER}");
    let alnum = format!("{alpha}{DIGITS}");
    match name {
        "digits" => DIGITS.to_string(),
        "hex" => format!("{DIGITS}abcdef"),
        "lower" => LOWER.to_string(),
        "upper" => UPPER.to_string(),
        "alpha" => alpha,
        "alnum" => alnum,
        "updigit" => format!("{UPPER}{DIGITS}"),
        "lowdigit" => format!("{LOWER}{DIGITS}"),
        "b64" => format!("{alnum}+/"),
        "b64url" => format!("{alnum}-_"),
        other => panic!("unknown placeholder {other}"),
    }
}

fn length(stream: &mut Stream, spec: &str) -> usize {
    let (low, high) = spec.split_once('-').unwrap_or((spec, spec));
    let low: u64 = low.parse().unwrap();
    let high: u64 = high.parse().unwrap();
    usize::try_from(low + stream.below(high - low + 1)).unwrap()
}

fn luhn_digit(body: &str) -> char {
    let sum: u32 = body
        .chars()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            let value = digit.to_digit(10).unwrap() * if index % 2 == 0 { 2 } else { 1 };
            if value > 9 {
                value - 9
            } else {
                value
            }
        })
        .sum();
    char::from_digit((10 - sum % 10) % 10, 10).unwrap()
}

fn grouped(text: &str) -> String {
    text.chars()
        .collect::<Vec<char>>()
        .chunks(4)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<String>>()
        .join(" ")
}

fn card(stream: &mut Stream, kind: &str) -> String {
    let (prefix, total) = match kind {
        "visa" => ("4", 16),
        "mc" => ("53", 16),
        _ => ("37", 15),
    };
    let body = format!("{prefix}{}", stream.run(DIGITS, total - prefix.len() - 1));
    format!("{body}{}", luhn_digit(&body))
}

fn iban(stream: &mut Stream, country: &str) -> String {
    let length = match country {
        "DE" | "GB" => 22,
        "FR" => 27,
        "ES" => 24,
        _ => 18,
    };
    let body = stream.run(DIGITS, length - 4);
    let remainder = body
        .chars()
        .chain(country.chars())
        .chain("00".chars())
        .fold(0u32, |remainder, symbol| {
            let value = symbol.to_digit(36).unwrap();
            (remainder * if value >= 10 { 100 } else { 10 } + value) % 97
        });
    format!("{country}{:02}{body}", 98 - remainder)
}

fn expand(stream: &mut Stream, template: &str) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        let brace = &rest[at..at + 1];
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix(brace) {
            out.push_str(brace);
            rest = after;
            continue;
        }
        let close = rest.find('}').unwrap();
        let (name, args) = rest[..close].split_once(':').unwrap();
        let (args, spaced) = match args.strip_suffix(":spaced") {
            Some(args) => (args, true),
            None => (args, false),
        };
        let made = match name {
            "lit" => args.to_string(),
            "pick" => stream
                .pick(&args.split(',').collect::<Vec<&str>>())
                .to_string(),
            "card" => card(stream, args),
            "nonluhn" => {
                let size = length(stream, args) - 1;
                let body = stream.run(DIGITS, size);
                let right = luhn_digit(&body).to_digit(10).unwrap();
                format!("{body}{}", (right + 1) % 10)
            }
            "iban" => iban(stream, args),
            "tokencrc" => {
                let size = length(stream, args);
                let body = stream.run(&alphabet("alnum"), size);
                let check = base62_padded(crc32(body.as_bytes()), 6);
                format!("{body}{check}")
            }
            other => {
                let size = length(stream, args);
                stream.run(&alphabet(other), size)
            }
        };
        out.push_str(&if spaced { grouped(&made) } else { made });
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/redaction")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn templates() -> Vec<String> {
    fixture("classes.json")
        .as_array()
        .unwrap()
        .iter()
        .map(|class| class["template"].as_str().unwrap().to_string())
        .collect()
}

fn corpus_texts(stream: &mut Stream) -> Vec<String> {
    let mut texts: Vec<String> = templates()
        .iter()
        .flat_map(|template| {
            (0..PER_TEMPLATE)
                .map(|_| expand(stream, template))
                .collect::<Vec<_>>()
        })
        .collect();
    let sentences = fixture("amendments.json");
    let planted = templates();
    texts.extend(
        sentences["sentences"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(index, sentence)| {
                let said = sentence["text"].as_str().unwrap();
                if index % 7 == 0 {
                    let key = expand(stream, &planted[index % planted.len()]);
                    format!("{said} {key}")
                } else {
                    said.to_string()
                }
            }),
    );
    texts
}

const WORDS: &[&str] = &[
    "the",
    "token",
    "Token",
    "TOKEN",
    "pa\u{17f}\u{17f}word",
    "PaSsWoRd",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "\u{17f}ecret",
    "SECRET",
    "api_key",
    "api-\u{212a}ey",
    "APIKEY",
    "private_key",
    "private-key",
    "signing_key",
    "access_key",
    "auth-key",
    "credentials",
    "username",
    "user_name",
    "u\u{17f}ername",
    "login",
    "LOGIN",
    "userid",
    "user_id",
    "account_name",
    "accountname",
    "aws_secret_access_key",
    "AW\u{17f}_SECRET_KEY",
    "Authorization:",
    "Bearer",
    "bearer",
    "postgres://",
    "POSTGRE\u{17f}://",
    "redis://",
    "@",
    "://",
    "eyJ",
    "AKIA",
    "sk-ant-",
    "T3BlbkFJ",
    "-----BEGIN ",
    "PRIVATE KEY",
    "-----",
    "-----END ",
    "[redacted:",
    "email]",
    "[redacted:secret]",
    "Project Falcon",
    "acme",
    "ACME",
    "jodoe",
    "/srv/people/jodoe",
    "/home/",
    "/Users/",
    "C:\\Users\\",
    "mallory",
    "+1",
    "+44",
    "415",
    "555",
    "0132",
    "(415)",
    "4111",
    "1111",
    "DE89",
    "GB82",
    "WEST",
    "base64,",
    "sha256-",
    "git",
    "hf_",
    "xox",
    ".eyJ",
    "_v1_",
    "do",
    "glpat-",
    "npm_",
    "ghp_",
    "github_pat_",
    "whsec_",
    "sq0",
    "k_live_",
    "s",
    "r",
    "gsk_",
    "sk-or-v1-",
    "AIza",
    "DefaultEndpointsProtocol=",
    ":AA",
    "hooks.slack.com/services/",
    "caf\u{e9}",
    "\u{20000}",
];

const JOINS: &[&str] = &[
    "", "", "", " ", " ", " ", "\n", "\r\n", "\t", "=", ":", " = ", ": ", "\"", "'", "\": \"",
    "=\"", "'='", ".", "-", "_", "/", "@", ",", ";", "(", ")", "<", ">", "\\", "\u{a0}",
    "\u{200b}",
];

fn mixed_text(stream: &mut Stream, planted: &[String]) -> String {
    let mut text = String::new();
    for _ in 0..=stream.below(PIECES_AT_MOST) {
        match stream.below(7) {
            0 => {
                let template =
                    &planted[usize::try_from(stream.below(planted.len() as u64)).unwrap()];
                let mut made = expand(stream, template);
                if stream.below(4) == 0 {
                    let keep = usize::try_from(stream.below(made.len() as u64)).unwrap();
                    made = made.chars().take(keep).collect();
                }
                text.push_str(&made);
            }
            1 => {
                let name = stream.pick(&["digits", "hex", "alnum", "b64", "b64url"]);
                let size = usize::try_from(stream.below(90)).unwrap();
                text.push_str(&stream.run(&alphabet(name), size));
            }
            2 => {
                text.push_str(stream.pick(&["ghp_", "ghs_", "npm_"]));
                text.push_str(&stream.run(&alphabet("alnum"), 36));
            }
            _ => text.push_str(stream.pick(WORDS)),
        }
        text.push_str(stream.pick(JOINS));
    }
    text
}

fn edge_texts(stream: &mut Stream) -> Vec<String> {
    let value = stream.run(&alphabet("alnum"), 40);
    let digits = stream.run(DIGITS, 4);
    vec![
        format!("pa\u{17f}\u{17f}word={value}"),
        format!("\u{17f}ECRET : \"{value}\""),
        format!("API_\u{212a}EY='{value}'"),
        format!("AW\u{17f}_\u{17f}ECRET_\u{212a}EY = {value}"),
        format!("aws_secret_access_key\t=\t{value}"),
        format!("u\u{17f}ername: mallory{digits}"),
        format!("LOGIN=\"mallory{digits}\""),
        format!("POSTGRE\u{17f}://app:{value}@db.internal/x"),
        format!("x.password\"  :  \"{value}"),
        format!("secretsecret token.key=={value}"),
        format!("credentials.{value}: {value}"),
        format!("a@b.co z@y.example.org _@-.io {digits}@{digits}.ab"),
        format!("+1{digits}{digits} +44 20 7946 0958 (415)555-{digits} 415-555-{digits}"),
        format!("4111111111111111 4111 1111 1111 1111 3782 822463 10005 {digits}"),
        "/home/mallory /Users/mallory C:\\Users\\mallory".to_string(),
    ]
}

fn configs() -> [RedactConfig; 2] {
    [
        RedactConfig::default(),
        RedactConfig {
            deny: vec![
                "Project Falcon".to_string(),
                "acme".to_string(),
                "\u{17f}pecial".to_string(),
            ],
            home: Some("/srv/people/jodoe".to_string()),
            user: Some("jodoe".to_string()),
            ..RedactConfig::default()
        },
    ]
}

fn fold(digest: u64, text: &str) -> u64 {
    text.bytes().fold(digest, |digest, byte| {
        (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn answers(group: &str, texts: &[String], out: &mut String, seen: &mut BTreeSet<String>) {
    let configs = configs();
    for (number, batch) in texts.chunks(BATCH).enumerate() {
        let mut digest = 0xcbf2_9ce4_8422_2325;
        let mut hits = 0;
        for text in batch {
            for config in &configs {
                let redacted = redact(text, config);
                let found = scan(text, config);
                hits += found.len();
                seen.extend(found.iter().map(|hit| hit.rule.clone()));
                digest = fold(digest, &redacted.text);
                digest = fold(digest, &format!("{:?}{found:?}", redacted.hits));
                digest = fold(digest, &format!("{:?}", deny_matches(text, config)));
            }
        }
        writeln!(
            out,
            "{group} {number} texts={} hits={hits} {digest:016x}",
            batch.len()
        )
        .unwrap();
    }
}

#[test]
fn every_text_of_the_corpus_and_of_the_generator_is_answered_as_on_the_base() {
    let mut stream = Stream(0x9e37_79b9_7f4a_7c15);
    let corpus = corpus_texts(&mut stream);
    let planted = templates();
    let mixed: Vec<String> = (0..MIXED_TEXTS)
        .map(|_| mixed_text(&mut stream, &planted))
        .collect();
    let long: Vec<String> = mixed
        .chunks(LONG_OF)
        .take(LONG_TEXTS)
        .map(<[String]>::concat)
        .collect();
    let mut got = String::new();
    let mut seen = BTreeSet::new();
    let edges = edge_texts(&mut stream);
    answers("corpus", &corpus, &mut got, &mut seen);
    answers("edges", &edges, &mut got, &mut seen);
    answers("mixed", &mixed, &mut got, &mut seen);
    answers("long", &long, &mut got, &mut seen);
    println!("{got}");
    let unseen: Vec<&str> = rule_names()
        .into_iter()
        .chain(["deny-list", "local-user", "home-directory"])
        .filter(|rule| !seen.contains(*rule))
        .collect();
    println!("rules no text reached: {unseen:?}");
    assert_eq!(got, ANSWERS);
}
