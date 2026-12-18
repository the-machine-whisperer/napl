#![cfg(feature = "proto")]

use napl_redact::check::{base62_padded, crc32};
use napl_redact::hit::{Hit, Tier};
use napl_redact::parity::check;
use napl_redact::scan::scan;
use napl_redact::secrets;
use napl_redact::wire::server_hits;

const B62: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const B64: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64URL: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
const UPPER_DIGIT: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const HEX: &str = "0123456789abcdef";
const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const ALPHA: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGITS: &str = "0123456789";

fn fill(alphabet: &str, length: usize, salt: usize) -> String {
    let chars: Vec<char> = alphabet.chars().collect();
    (0..length)
        .map(|index| chars[(index * 7 + salt * 13 + index * index) % chars.len()])
        .collect()
}

fn checked_body(salt: usize) -> String {
    let entropy = fill(B62, 30, salt);
    let checksum = base62_padded(crc32(entropy.as_bytes()), 6);
    format!("{entropy}{checksum}")
}

fn jwt(salt: usize) -> String {
    format!(
        "eyJ{}.eyJ{}.{}",
        fill(B64URL, 34, salt),
        fill(B64URL, 60, salt + 1),
        fill(B64URL, 43, salt + 2)
    )
}

fn private_key(kind: &str) -> String {
    format!(
        "-----BEGIN {kind} PRIVATE KEY-----\n{}\n{}\n-----END {kind} PRIVATE KEY-----",
        fill(B64, 64, 3),
        fill(B64, 40, 4)
    )
}

fn high_cases() -> Vec<(&'static str, String)> {
    vec![
        ("aws-access-key-id", format!("{}{}", ["AK", "IA"].concat(), fill(UPPER_DIGIT, 16, 1))),
        ("aws-secret-access-key", format!("aws_secret_access_key = {}", fill(B64, 40, 2))),
        ("gcp-api-key", format!("{}{}", ["AI", "za"].concat(), fill(B64URL, 35, 3))),
        (
            "azure-storage-connection-string",
            format!(
                "DefaultEndpointsProtocol=https;AccountName={};AccountKey={}==;EndpointSuffix=core.windows.net",
                fill(LOWER, 10, 4),
                fill(B64, 86, 5)
            ),
        ),
        ("digitalocean-token", format!("dop_v1_{}", fill(HEX, 64, 6))),
        ("github-token", format!("{}{}", ["gh", "p_"].concat(), checked_body(7))),
        (
            "github-fine-grained-pat",
            format!("github_pat_{}_{}", fill(B62, 22, 8), fill(B62, 59, 9)),
        ),
        ("gitlab-pat", format!("glpat-{}", fill(B64URL, 20, 10))),
        ("npm-access-token", format!("npm_{}", checked_body(11))),
        (
            "slack-token",
            format!("xoxb-{}-{}-{}", fill(DIGITS, 12, 12), fill(DIGITS, 13, 13), fill(B62, 24, 14)),
        ),
        (
            "slack-webhook-url",
            format!(
                "https://hooks.slack.com/services/T{}/B{}/{}",
                fill(UPPER_DIGIT, 10, 15),
                fill(UPPER_DIGIT, 10, 16),
                fill(B62, 24, 17)
            ),
        ),
        (
            "discord-bot-token",
            format!("M{}.{}.{}", fill(B62, 23, 18), fill(B64URL, 6, 19), fill(B64URL, 27, 20)),
        ),
        ("telegram-bot-token", format!("{}:AA{}", fill(DIGITS, 10, 21), fill(B64URL, 33, 22))),
        ("stripe-live-key", format!("sk_live_{}", fill(B62, 24, 23))),
        ("stripe-webhook-secret", format!("whsec_{}", fill(B62, 32, 24))),
        ("square-access-token", format!("sq0atp-{}", fill(B64URL, 22, 25))),
        ("jwt", jwt(26)),
        ("jwt", format!("Authorization: Bearer {}", jwt(27))),
        ("private-key-block", private_key("RSA")),
        ("private-key-block", private_key("OPENSSH")),
        (
            "database-url",
            format!("postgres://{}:{}@db.internal.example.net:5432/app", fill(LOWER, 6, 28), fill(B62, 18, 29)),
        ),
        (
            "database-url",
            format!(
                "mongodb+srv://{}:{}@cluster.abcde.mongodb.net/app?retryWrites=true",
                fill(LOWER, 6, 30),
                fill(B62, 18, 31)
            ),
        ),
        ("anthropic-api-key", format!("sk-ant-api03-{}AA", fill(B64URL, 93, 32))),
        ("openai-api-key", format!("sk-{}T3BlbkFJ{}", fill(B62, 20, 33), fill(B62, 20, 34))),
        ("huggingface-token", format!("hf_{}", fill(ALPHA, 34, 35))),
        ("groq-api-key", format!("gsk_{}", fill(B62, 52, 36))),
        ("openrouter-api-key", format!("sk-or-v1-{}", fill(HEX, 64, 37))),
    ]
}

fn covers(hits: &[Hit], rule: &str, tier: Tier, start: usize, end: usize) -> bool {
    hits.iter()
        .any(|hit| hit.rule == rule && hit.tier == tier && hit.start <= start && end <= hit.end)
}

fn wrapped(secret: &str, variant: usize) -> (String, usize, usize) {
    let (before, after) = match variant {
        0 => (
            "Keep the module small. Use ",
            " for the staging environment.",
        ),
        1 => ("Keep the module small. (for example ", ")"),
        2 => ("For the first run set ", ", then: keep the module small."),
        _ => (
            "Keep the module small. The reviewer pasted ",
            " here by mistake.",
        ),
    };
    let start = before.len();
    (
        format!("{before}{secret}{after}"),
        start,
        start + secret.len(),
    )
}

#[test]
fn every_high_rule_has_a_case_below() {
    let mut named: Vec<&str> = high_cases().iter().map(|(rule, _)| *rule).collect();
    named.push("private-key-header");
    named.sort_unstable();
    named.dedup();
    let mut specified: Vec<&str> = secrets::SPECS
        .iter()
        .filter(|spec| spec.tier == Tier::High)
        .map(|spec| spec.rule)
        .collect();
    specified.sort_unstable();
    assert_eq!(named, specified);
}

#[test]
fn each_high_secret_is_found_and_covered_in_every_sentence_phrasing() {
    for (rule, secret) in high_cases() {
        for variant in 0..4 {
            let (text, start, end) = wrapped(&secret, variant);
            let hits = scan(&text);
            assert!(
                covers(&hits, rule, Tier::High, start, end),
                "{rule} variant {variant}: {hits:?}"
            );
        }
    }
}

#[test]
fn a_bearer_header_is_one_hit_that_starts_at_the_header() {
    let text = format!("Authorization: Bearer {}", jwt(40));
    let hits = scan(&text);
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!((hits[0].start, hits[0].end), (0, text.len()));
}

#[test]
fn a_private_key_header_without_its_footer_is_still_blocked() {
    let text = "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA";
    let hits = scan(text);
    assert!(
        covers(&hits, "private-key-header", Tier::High, 0, 31),
        "{hits:?}"
    );
}

#[test]
fn a_token_with_a_broken_checksum_is_medium_not_high() {
    let mut body = checked_body(41);
    let last = body.pop().unwrap();
    body.push(if last == 'a' { 'b' } else { 'a' });
    for text in [
        format!("{}{body}", ["gh", "p_"].concat()),
        format!("npm_{body}"),
    ] {
        let hits = scan(&text);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].tier, Tier::Medium);
        assert!(hits[0].rule.ends_with("-unchecked"));
    }
}

#[test]
fn a_secret_inside_a_longer_word_is_not_matched() {
    let key = format!("{}{}", ["AK", "IA"].concat(), fill(UPPER_DIGIT, 16, 50));
    assert!(scan(&format!("x{key}")).is_empty());
    assert!(scan(&format!("{key}Z")).is_empty());
    assert!(!scan(&format!("({key})")).is_empty());
}

#[test]
fn sensitive_key_assignments_are_medium_hits_on_the_value() {
    let value = fill(B62, 20, 60);
    let long = fill(B62, 40, 61);
    let cases = [
        format!("DB_PASSWORD={value}"),
        format!("NODE_ENV=production\nPORT=8080\nDATABASE_PASSWORD={value}\nLOG_LEVEL=info"),
        format!("database:\n  host: db.internal\n  password: {value}"),
        format!("[database]\nuser = app\npassword = {value}"),
        format!("{{\"user\": \"app\", \"password\": \"{value}\"}}"),
        format!("spring.datasource.password={value}"),
        format!("\"client_secret\": \"{long}\""),
        format!("api_key = \"{long}\""),
        format!("signing_key: {}=", fill(B64, 43, 62)),
    ];
    for text in cases {
        let hits = scan(&text);
        let value_start = text
            .find(&value[..6])
            .or_else(|| text.find(&long[..6]))
            .or_else(|| text.find("signing_key: ").map(|at| at + 13));
        assert!(
            hits.iter().any(|hit| hit.tier == Tier::Medium
                && value_start.is_some_and(|start| hit.start == start || hit.start + 1 == start)),
            "{text}: {hits:?}"
        );
    }
}

#[test]
fn personal_data_is_found_in_each_supported_shape() {
    let rules_for = |text: &str| -> Vec<&'static str> {
        scan(text)
            .into_iter()
            .filter(|hit| hit.tier == Tier::Pii)
            .map(|hit| hit.rule)
            .collect()
    };
    assert_eq!(rules_for("mail alice.example@site.org now"), vec!["email"]);
    assert_eq!(
        rules_for("From: Alice Doe <alice@corp.example.co.uk>"),
        vec!["email"]
    );
    assert_eq!(rules_for("tel: +14155550132"), vec!["phone-international"]);
    assert_eq!(rules_for("+44 7123 456789"), vec!["phone-international"]);
    assert_eq!(rules_for("call (415) 555-0132 today"), vec!["phone-us"]);
    assert_eq!(rules_for("card: 4111 1111 1111 1111"), vec!["payment-card"]);
    assert_eq!(rules_for("5555555555554444"), vec!["payment-card"]);
    assert_eq!(rules_for("3782 822463 10005"), vec!["payment-card"]);
    assert_eq!(rules_for("IBAN: GB82 WEST 1234 5698 7654 32"), vec!["iban"]);
    assert_eq!(rules_for("DE89370400440532013000"), vec!["iban"]);
    assert_eq!(rules_for("see /home/alice/work/main.rs"), vec!["home-path"]);
    assert_eq!(rules_for("/Users/alice/Library/log.txt"), vec!["home-path"]);
    assert_eq!(
        rules_for(r"C:\Users\alice\Documents\a.txt"),
        vec!["home-path"]
    );
    assert_eq!(
        rules_for("\"username\": \"mallory\""),
        vec!["username-field"]
    );
    assert_eq!(rules_for("login: mallory"), vec!["username-field"]);
}

#[test]
fn text_that_only_looks_like_a_secret_reports_nothing() {
    let sha = fill(HEX, 40, 70);
    let digest = fill(HEX, 64, 71);
    let blob = fill(B64, 220, 72);
    let clean = [
        format!("commit {sha}"),
        format!("git checkout {}", &sha[..7]),
        format!("sha256:{digest}"),
        format!("image/name@sha256:{digest}"),
        format!("{}-{}-4{}-a{}-{}", &sha[..8], &sha[8..12], &sha[12..15], &sha[15..18], &sha[18..30]),
        format!("data:image/png;base64,iVBORw0KGgo{blob}=="),
        format!("url(data:font/woff2;base64,d09GMgABAAAA{blob}==)"),
        format!("\"integrity\": \"sha512-{}==\"", fill(B64, 86, 73)),
        format!("https://github.com/org/repo/blob/{sha}/src/lib/mod.rs#L12-L40"),
        "https://www.example.com/search?q=rust+regex&page=2&sort=asc&utm_source=docs&ref=ab12cd34ef56".to_string(),
        "order 1234567890123456".to_string(),
        "2025-06-15T09:30:45Z".to_string(),
        "password_min_length: 12".to_string(),
        "token_ttl_seconds: 3600".to_string(),
        "The password policy needs twelve characters and a token is refreshed hourly.".to_string(),
        "let token = c.len_utf16();".to_string(),
        "SYNC_TOKEN: lock_token(name)".to_string(),
        "git@github.com:org/repo.git".to_string(),
        "const ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_'".to_string(),
        "postgres://${USER}:${PASSWORD}@host/db".to_string(),
        "ConfirmationHandlerFactoryProviderManager".to_string(),
    ];
    for text in clean {
        assert!(scan(&text).is_empty(), "{text}: {:?}", scan(&text));
    }
}

#[test]
fn a_long_mixed_run_is_a_medium_high_entropy_hit_and_a_short_one_is_not() {
    let run = fill(B64URL, 48, 80);
    let hits = scan(&format!("x = {run}"));
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!(
        (hits[0].tier, hits[0].rule),
        (Tier::Medium, "high-entropy-string")
    );
    assert!(scan(&format!("x = {}", fill(B64URL, 20, 81))).is_empty());
}

#[test]
fn hits_come_back_sorted_and_without_a_contained_weaker_duplicate() {
    let text = format!(
        "mail bob.smith@site.org and postgres://app:{}@db.internal.example.net/app",
        fill(B62, 18, 90)
    );
    let hits = scan(&text);
    let mut sorted = hits.clone();
    sorted.sort();
    assert_eq!(hits, sorted);
    assert_eq!(hits.iter().filter(|hit| hit.tier == Tier::High).count(), 1);
    assert!(hits.iter().all(|hit| hit.rule != "email" || hit.start < 20));
}

fn unchecked_and_partial_texts() -> Vec<String> {
    vec![
        format!("token ghp_{} end", fill(B62, 36, 21)),
        format!("npm_{}", fill(B62, 36, 22)),
        "-----BEGIN RSA PRIVATE KEY-----".to_string(),
        format!("x = {}", fill(B64URL, 48, 80)),
    ]
}

fn mixed_texts() -> Vec<String> {
    let mut fragments: Vec<String> = high_cases().into_iter().map(|(_, secret)| secret).collect();
    fragments.extend(
        [
            "\u{e9}\u{e9}",
            "\u{1f600}",
            "\u{4e2d}\u{6587}",
            "\r\n",
            "\n",
            "\t",
            " ",
            "=",
            ":",
            "\"",
            "'",
            "@",
            "+",
            "/",
            "-",
            "_",
            ".",
            "(",
            ")",
            "password",
            "token",
            "login",
            "user_id",
            "/home/",
            "C:\\Users\\",
            "+44 ",
            "4111 1111 1111 1111",
            "GB82 WEST 1234 5698 7654 32",
            "postgres://",
            "eyJ",
            "-----BEGIN ",
            "PRIVATE KEY-----",
            "bob@site.org",
            "(415) 555-0132",
            "0123456789",
            "ABCDEFGHIJ",
            "git@",
        ]
        .map(String::from),
    );
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        usize::try_from(state % u64::try_from(bound).unwrap()).unwrap()
    };
    let mut texts: Vec<String> = (0..1500)
        .map(|_| {
            (0..1 + next(14))
                .map(|_| fragments[next(fragments.len())].clone())
                .collect::<String>()
        })
        .collect();
    texts.extend(unchecked_and_partial_texts());
    texts
}

#[test]
fn adversarial_text_never_panics_and_every_hit_is_a_valid_byte_range() {
    for text in mixed_texts() {
        for hit in scan(&text) {
            assert!(
                hit.start < hit.end && hit.end <= text.len(),
                "{text:?} {hit:?}"
            );
            assert!(
                text.is_char_boundary(hit.start) && text.is_char_boundary(hit.end),
                "{text:?} {hit:?}"
            );
        }
    }
}

#[test]
fn the_client_scan_and_the_server_rescan_agree_on_adversarial_text() {
    let texts = mixed_texts();
    let report = check(&texts, server_hits);
    assert_eq!(report.items, texts.len());
    assert!(report.differing.is_empty(), "{:?}", report.differing);
}

#[test]
fn every_rule_fires_somewhere_in_the_parity_texts() {
    let texts = mixed_texts();
    let fired: std::collections::HashSet<&str> = texts
        .iter()
        .flat_map(|text| scan(text))
        .map(|hit| hit.rule)
        .collect();
    let unexercised: Vec<&str> = napl_redact::scan::rule_names()
        .into_iter()
        .filter(|name| !fired.contains(name))
        .collect();
    assert!(unexercised.is_empty(), "unexercised rules: {unexercised:?}");
}

#[test]
fn a_text_with_tens_of_thousands_of_hits_is_settled_in_one_pass() {
    let text = "mail bob.smith@site.org ".repeat(40_000);
    assert_eq!(scan(&text).len(), 40_000);
}
