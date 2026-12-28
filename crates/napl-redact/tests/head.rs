use napl_redact::check::{base62_padded, crc32};
use napl_redact::scan::rule_names;
use napl_redact::{redact, redact_head, RedactConfig, PREVIEW_WINDOW};

const CUT_EDGE: usize = PREVIEW_WINDOW - 1024;
const SHOWN_PART: usize = 8;
const TAIL_BYTES: usize = 3000;
const RANDOM_TEXTS: usize = 90;

struct Stream(u64);

impl Stream {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }

    fn run(&mut self, alphabet: &str, length: usize) -> String {
        let chars: Vec<char> = alphabet.chars().collect();
        (0..length)
            .map(|_| chars[self.below(chars.len())])
            .collect()
    }

    fn alnum(&mut self, length: usize) -> String {
        self.run(
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            length,
        )
    }

    fn hex(&mut self, length: usize) -> String {
        self.run("0123456789abcdef", length)
    }

    fn upper(&mut self, length: usize) -> String {
        self.run("ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789", length)
    }

    fn digits(&mut self, length: usize) -> String {
        self.run("0123456789", length)
    }
}

struct Planted {
    rule: &'static str,
    text: String,
    secret: String,
}

fn whole(rule: &'static str, secret: String) -> Planted {
    Planted {
        rule,
        text: secret.clone(),
        secret,
    }
}

fn within(rule: &'static str, lead: &str, secret: String, trail: &str) -> Planted {
    Planted {
        rule,
        text: format!("{lead}{secret}{trail}"),
        secret,
    }
}

fn checked(stream: &mut Stream) -> String {
    let body = stream.alnum(30);
    let sum = base62_padded(crc32(body.as_bytes()), 6);
    format!("{body}{sum}")
}

fn pem(stream: &mut Stream, lines: usize) -> String {
    let body: Vec<String> = (0..lines).map(|_| stream.alnum(64)).collect();
    format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----",
        body.join("\n")
    )
}

fn planted(stream: &mut Stream) -> Vec<Planted> {
    let jwt = format!(
        "eyJ{}.eyJ{}.{}",
        stream.alnum(24),
        stream.alnum(24),
        stream.alnum(32)
    );
    vec![
        whole("aws-access-key-id", format!("AKIA{}", stream.upper(16))),
        within(
            "aws-secret-access-key",
            "",
            format!("aws_secret_access_key = {}", stream.alnum(40)),
            "",
        ),
        whole("gcp-api-key", format!("AIza{}", stream.alnum(35))),
        whole(
            "azure-storage-connection-string",
            format!(
                "DefaultEndpointsProtocol=https;AccountName=acct{};AccountKey={}==",
                stream.digits(6),
                stream.alnum(86)
            ),
        ),
        whole("digitalocean-token", format!("dop_v1_{}", stream.hex(64))),
        whole("github-token", format!("ghp_{}", checked(stream))),
        whole(
            "github-token-unchecked",
            format!("gho_{}", stream.alnum(36)),
        ),
        whole(
            "github-fine-grained-pat",
            format!("github_pat_{}_{}", stream.alnum(22), stream.alnum(59)),
        ),
        whole("gitlab-pat", format!("glpat-{}", stream.alnum(20))),
        whole("npm-access-token", format!("npm_{}", checked(stream))),
        whole(
            "npm-access-token-unchecked",
            format!("npm_{}", stream.alnum(36)),
        ),
        whole(
            "slack-token",
            format!(
                "xoxb-{}-{}-{}",
                stream.digits(11),
                stream.digits(11),
                stream.alnum(24)
            ),
        ),
        whole(
            "slack-webhook-url",
            format!(
                "https://hooks.slack.com/services/T{}/B{}/{}",
                stream.upper(9),
                stream.upper(9),
                stream.alnum(24)
            ),
        ),
        whole(
            "discord-bot-token",
            format!(
                "M{}.{}.{}",
                stream.alnum(23),
                stream.alnum(6),
                stream.alnum(30)
            ),
        ),
        whole(
            "telegram-bot-token",
            format!("{}:AA{}", stream.digits(9), stream.alnum(33)),
        ),
        whole("stripe-live-key", format!("sk_live_{}", stream.alnum(24))),
        whole(
            "stripe-webhook-secret",
            format!("whsec_{}", stream.alnum(32)),
        ),
        whole(
            "square-access-token",
            format!("sq0atp-{}", stream.alnum(22)),
        ),
        whole("jwt", format!("Authorization: Bearer {jwt}")),
        whole("private-key-block", pem(stream, 8)),
        within(
            "private-key-header",
            "",
            "-----BEGIN OPENSSH PRIVATE KEY-----".to_string(),
            "",
        ),
        whole(
            "database-url",
            format!("postgres://app:{}@db.internal:5432/prod", stream.alnum(18)),
        ),
        whole(
            "anthropic-api-key",
            format!("sk-ant-api03-{}", stream.alnum(95)),
        ),
        whole(
            "openai-api-key",
            format!("sk-proj-{}T3BlbkFJ{}", stream.alnum(24), stream.alnum(24)),
        ),
        whole("huggingface-token", format!("hf_{}", stream.alnum(34))),
        whole("groq-api-key", format!("gsk_{}", stream.alnum(52))),
        whole("openrouter-api-key", format!("sk-or-v1-{}", stream.hex(64))),
        within(
            "credential-assignment",
            "password=\"",
            stream.alnum(20),
            "\"",
        ),
        whole("high-entropy-string", format!("Zq7{}Xv2", stream.alnum(40))),
        whole("email", format!("mallory.{}@site.org", stream.alnum(8))),
        whole(
            "phone-international",
            format!("+44 20 7946 {}", stream.digits(4)),
        ),
        whole("phone-us", format!("(415) 555-{}", stream.digits(4))),
        whole("payment-card", "4111 1111 1111 1111".to_string()),
        within(
            "home-path",
            "",
            format!("/home/mallory{}", stream.alnum(8)),
            "",
        ),
        within(
            "username-field",
            "username: ",
            format!("mallory{}", stream.alnum(8)),
            "",
        ),
        whole("iban", "DE89370400440532013000".to_string()),
        whole("deny-list", "Bluefinch Initiative".to_string()),
        whole("local-user", "jodoelongname".to_string()),
        whole("home-directory", "/srv/people/jodoe".to_string()),
    ]
}

fn config() -> RedactConfig {
    RedactConfig {
        deny: vec![
            "Bluefinch Initiative".to_string(),
            "amber\nfalcon rising".to_string(),
        ],
        home: Some("/srv/people/jodoe".to_string()),
        user: Some("jodoelongname".to_string()),
        ..RedactConfig::default()
    }
}

const FILLERS: [&str; 4] = [
    "alpha beta gamma delta epsilon ",
    "read the store and report\n",
    "run,of,one,piece.",
    "caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{20000}\u{20000} na\u{ef}ve\n",
];

fn filled(filler: &str, bytes: usize) -> String {
    let mut out = filler.repeat(bytes / filler.len() + 1);
    while out.len() > bytes {
        out.pop();
    }
    while out.len() < bytes {
        out.push('.');
    }
    out
}

struct Shown {
    preview: String,
    whole: String,
}

fn part_of<'a>(shown: &str, secret: &'a str) -> Option<&'a str> {
    let edges: Vec<usize> = secret
        .char_indices()
        .map(|(at, _)| at)
        .chain([secret.len()])
        .collect();
    edges
        .windows(SHOWN_PART + 1)
        .map(|part| &secret[part[0]..part[SHOWN_PART]])
        .find(|part| shown.contains(part))
}

#[derive(Default)]
struct Held {
    cases: usize,
    wrong: Vec<String>,
    longest: usize,
}

impl Held {
    fn hold(&mut self, what: &str, text: &str, config: &RedactConfig) -> Shown {
        let head = redact_head(text, config);
        let full = redact(text, config).text;
        self.cases += 1;
        self.longest = self.longest.max(head.text.len());
        if !full.starts_with(&head.text) {
            let at = head
                .text
                .bytes()
                .zip(full.bytes())
                .take_while(|(left, right)| left == right)
                .count();
            let from = (0..=at)
                .rev()
                .find(|i| head.text.is_char_boundary(*i))
                .unwrap_or(0);
            self.wrong.push(format!(
                "{what}: the preview leaves the redaction at byte {at}: {:?}",
                head.text[from..].chars().take(80).collect::<String>()
            ));
        }
        assert_eq!(head.whole, text.len() <= PREVIEW_WINDOW, "{what}");
        Shown {
            preview: head.text,
            whole: full,
        }
    }

    fn hides(&mut self, what: &str, shown: &Shown, secret: &str) {
        if let Some(part) = part_of(&shown.whole, secret) {
            self.wrong
                .push(format!("{what}: the whole redaction shows {part:?} too"));
        }
        if let Some(part) = part_of(&shown.preview, secret) {
            self.wrong
                .push(format!("{what}: the preview shows {part:?}"));
        }
    }

    fn done(self) {
        println!(
            "held {} previews, the longest {} bytes",
            self.cases, self.longest
        );
        assert!(
            self.wrong.is_empty(),
            "{} of {}:\n{}",
            self.wrong.len(),
            self.cases,
            self.wrong
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<String>>()
                .join("\n")
        );
    }
}

fn places(length: usize) -> Vec<usize> {
    let mut places = vec![40];
    for edge in [CUT_EDGE, PREVIEW_WINDOW] {
        places.extend([
            edge.saturating_sub(length + 40),
            edge.saturating_sub(length),
            edge.saturating_sub(length / 2),
            edge - 1,
            edge,
            edge + 3,
        ]);
    }
    places
}

fn around(filler: &str, at: usize, parted: &str, planted: &str) -> String {
    format!(
        "{}{parted}{planted}{parted}{}",
        filled(filler, at),
        filled(filler, TAIL_BYTES + PREVIEW_WINDOW.saturating_sub(at))
    )
}

#[test]
fn a_preview_hides_a_key_of_every_rule_at_before_and_across_each_edge() {
    let mut stream = Stream(0x2545_f491_4f6c_dd1d);
    let config = config();
    let mut held = Held::default();
    let keys = planted(&mut stream);
    let missing: Vec<&str> = rule_names()
        .into_iter()
        .chain(["deny-list", "local-user", "home-directory"])
        .filter(|rule| !keys.iter().any(|key| key.rule == *rule))
        .collect();
    assert!(missing.is_empty(), "no planted key for {missing:?}");
    for (number, key) in keys.iter().enumerate() {
        let alone = redact(&format!("use {} now", key.text), &config);
        assert!(
            alone.hits.iter().any(|hit| hit.rule == key.rule),
            "{}: {:?}",
            key.rule,
            alone.hits
        );
        for (index, at) in places(key.text.len()).into_iter().enumerate() {
            let filler = FILLERS[(number + index) % FILLERS.len()];
            let parted = if index % 2 == 0 { " " } else { "\n" };
            let what = format!("{} at {at} among {filler:?}", key.rule);
            let text = around(filler, at, parted, &key.text);
            let shown = held.hold(&what, &text, &config);
            held.hides(&what, &shown, &key.secret);
        }
    }
    held.done();
}

#[test]
fn a_secret_that_runs_past_the_window_is_hidden_from_its_start() {
    let mut stream = Stream(0x6c07_8965_5a1f_0b4d);
    let config = config();
    let mut held = Held::default();
    let words: Vec<String> = (0..1500).map(|_| stream.alnum(7)).collect();
    let jwt = format!(
        "eyJ{}.eyJ{}.{}",
        stream.alnum(4000),
        stream.alnum(4000),
        stream.alnum(2000)
    );
    let long: Vec<(&str, String, String, &str)> = vec![
        (
            "gitlab",
            String::new(),
            format!("glpat-{}", stream.alnum(9000)),
            "",
        ),
        ("jwt", "Authorization: Bearer ".to_string(), jwt, ""),
        (
            "quoted password",
            "password = \"".to_string(),
            words.join(" "),
            "\"",
        ),
        (
            "single quoted",
            "api_key: '".to_string(),
            words.join(" "),
            "'",
        ),
        (
            "bare password",
            "password=".to_string(),
            stream.alnum(9000),
            "",
        ),
        (
            "database url",
            String::new(),
            format!("redis://app:{}@h/", stream.alnum(9000)),
            "",
        ),
        ("key block", String::new(), pem(&mut stream, 200), ""),
        (
            "run",
            String::new(),
            format!("Zq7{}", stream.alnum(9000)),
            "",
        ),
        (
            "address",
            String::new(),
            format!("{}@site.org", stream.alnum(9000)),
            "",
        ),
        (
            "live key",
            "key ".to_string(),
            format!("sk_live_{}", stream.alnum(9000)),
            "",
        ),
    ];
    for (number, (name, lead, secret, trail)) in long.iter().enumerate() {
        for (index, at) in [40, CUT_EDGE - 200, CUT_EDGE - 3, CUT_EDGE + 40]
            .into_iter()
            .enumerate()
        {
            let filler = FILLERS[(number + index) % FILLERS.len()];
            let text = format!(
                "{} {lead}{secret}{trail} and after\n{}",
                filled(filler, at),
                filled(FILLERS[0], TAIL_BYTES + PREVIEW_WINDOW)
            );
            let what = format!("{name} at {at} among {filler:?}");
            let shown = held.hold(&what, &text, &config);
            held.hides(&what, &shown, secret);
        }
    }
    held.done();
}

#[test]
fn a_private_key_that_ends_beyond_the_window_takes_nothing_with_it_before_its_line() {
    let mut stream = Stream(0x1234_5678_9abc_def1);
    let config = config();
    let mut held = Held::default();
    let header = "-----BEGIN RSA PRIVATE KEY-----";
    let footer = "-----END RSA PRIVATE KEY-----";
    let body = (0..150)
        .map(|_| stream.alnum(64))
        .collect::<Vec<String>>()
        .join("\n");
    let google = format!("AIza{}", stream.run("abcdefghijklmnopqrstuvwxyz", 35));
    let name = format!("mallory{}", stream.alnum(8));
    let leads = [
        ("own line", "the key follows:\n".to_string(), String::new()),
        ("same line", "the key follows: ".to_string(), String::new()),
        ("glued google key", format!("x\n{google}"), google.clone()),
        ("glued login", format!("x\nlogin=\"{name}"), name.clone()),
        (
            "glued url",
            format!("x\npostgres://app:{name}@"),
            name.clone(),
        ),
        ("open quote", format!("x\npassword=\"{name} "), name.clone()),
        ("credential", "x\npassword: ".to_string(), String::new()),
    ];
    for (what, lead, secret) in &leads {
        let tails = [
            format!("{footer} tail\" end"),
            format!("{footer}\" end"),
            "no end".to_string(),
        ];
        for tail in tails {
            let text = format!(
                "{}{lead}{header}\n{body}\n{tail}\n",
                filled(FILLERS[1], 300)
            );
            let shown = held.hold(what, &text, &config);
            if part_of(&shown.whole, secret).is_none() {
                held.hides(what, &shown, secret);
            }
            held.hides(what, &shown, &body[..200]);
            let one_line = text.replace('\n', " ");
            let shown = held.hold(&format!("{what}, one line"), &one_line, &config);
            if part_of(&shown.whole, secret).is_none() {
                held.hides(what, &shown, secret);
            }
        }
    }
    let block = pem(&mut stream, 40);
    let lead = format!("x\nlogin=\"{name}");
    let before = PREVIEW_WINDOW - 10 - lead.len() - block.len();
    let text = format!(
        "{}{lead}{block}cd{}\" end\n{}",
        filled(FILLERS[1], before),
        "z".repeat(20),
        filled(FILLERS[0], TAIL_BYTES)
    );
    let shown = held.hold("a key joining two lines", &text, &config);
    held.hides("a key joining two lines", &shown, &name);
    let plain = format!(
        "{}the key follows:\n{header}\n{body}\n",
        filled(FILLERS[1], 300)
    );
    let shown = held.hold("marker", &plain, &config);
    let end = "the key follows:\n[redacted:private-key]";
    assert!(shown.preview.ends_with(end), "{:?}", shown.preview);
    let words = (0..1200)
        .map(|_| "PRIVATE")
        .collect::<Vec<&str>>()
        .join(" ");
    let text = format!(
        "{}note -----BEGIN {words} PRIVATE KEY-----\n{body}\n",
        filled(FILLERS[1], 300)
    );
    let shown = held.hold("header of many words", &text, &config);
    held.hides("header of many words", &shown, "-----BEGIN PRIVATE");
    held.done();
}

#[test]
fn a_preview_of_many_matches_and_of_random_text_is_a_start_of_the_redaction() {
    let mut stream = Stream(0x9e37_79b9_7f4a_7c15);
    let config = config();
    let mut held = Held::default();
    for (what, piece) in [
        ("addresses on lines", "mail bob.smith@site.org\n"),
        ("addresses in a row", "bob.smith@site.org "),
        (
            "assignments",
            "token=Zq81xLmPt0Vr5Ws password: 'aaaa bbbb cccc' ",
        ),
        ("phones", "(415) 555-0132, +1 415 555 0132; "),
        (
            "multibyte",
            "\u{e9}a@b.co\u{20000} \u{65e5}login: mallory99 ",
        ),
        ("denied over lines", "amber\nfalcon rising "),
        ("markers", "[redacted:secret] [redacted:ema "),
    ] {
        let text = piece.repeat(PREVIEW_WINDOW / piece.len() + 80);
        held.hold(what, &text, &config);
    }
    for shift in 0..8 {
        let text = format!("{}{}", "x".repeat(shift), "\u{20000} ".repeat(2600));
        held.hold("a cut inside a character", &text, &config);
    }
    let keys = planted(&mut stream);
    let joins: [&[&str]; 4] = [
        &[" ", " ", "\n", "=", ": ", "\"", "", "'"],
        &[" ", " ", " ", "=", " = ", "\"", "'", "@", ""],
        &["", "", ",", ";", "=", ":", "\"", "'", "\",\"", "."],
        &[" ", "\n", "\n", "\r\n", "\t", "\u{a0}", "\u{200b}", "\""],
    ];
    let words = [
        "the",
        "password",
        "token",
        "secret",
        "login",
        "username",
        "amber",
        "falcon rising",
        "-----BEGIN ",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----END RSA PRIVATE KEY-----",
        "PRIVATE KEY",
        "postgres://",
        "eyJ",
        "+1",
        "415",
        "4111",
        "DE89",
        "[redacted:",
        "email]",
        "Authorization:",
        "Bearer",
        "@",
        "://",
        "/home/",
        "AKIA",
        "sk-ant-",
        "ghp_",
    ];
    for number in 0..RANDOM_TEXTS {
        let join = joins[number % joins.len()];
        let target = PREVIEW_WINDOW - 600 + stream.below(3200);
        let mut text = String::new();
        while text.len() < target {
            match stream.below(9) {
                0 => text.push_str(&keys[stream.below(keys.len())].text),
                1 => {
                    let size = stream.below(60);
                    text.push_str(&stream.alnum(size));
                }
                _ => text.push_str(stream.pick(&words)),
            }
            text.push_str(stream.pick(join));
        }
        held.hold(&format!("random text {number}"), &text, &config);
    }
    held.done();
}

#[test]
fn a_preview_reads_no_further_than_the_window() {
    let config = config();
    let start = "read the store and report\n".repeat(400);
    let near = format!("{start}{}", "more words here\n".repeat(40));
    let far = format!("{start}{}", "more words here\n".repeat(400_000));
    let shown = redact_head(&near, &config);
    assert_eq!(redact_head(&far, &config), shown);
    assert!(!shown.whole);
    assert!(shown.text.len() >= CUT_EDGE - 4, "{}", shown.text.len());
    assert!(redact_head("short", &config).whole);
}

const PLAIN_LINE: &str = "The store reads.\n";
const LOW_ENTROPY: &str = "correct.horse.battery.staple.";
const MIXED: &str = "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF";

fn lines(bytes: usize) -> String {
    PLAIN_LINE.repeat(bytes / PLAIN_LINE.len())
}

fn cycled(piece: &str, bytes: usize) -> String {
    piece.chars().cycle().take(bytes).collect()
}

fn short_block(bytes: usize) -> String {
    let body = vec![cycled(MIXED, 64); bytes / 64].join("\n");
    format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----")
}

fn reaching(lead: String, piece: &str, until: usize) -> String {
    let filler = cycled(piece, until - lead.len());
    lead + &filler
}

struct Sunk {
    what: &'static str,
    deny: String,
    before: String,
    text: String,
    secret: String,
}

fn sunk_url(what: &'static str, deny: String, until: usize, tail: &str) -> Sunk {
    let before = lines(6900);
    let url = reaching(format!("{before}postgres://app:"), LOW_ENTROPY, until);
    let secret = url[before.len()..].replace("postgres://app:", "");
    Sunk {
        what,
        deny,
        before,
        text: format!("{url}{tail} and more\n{}", lines(500)),
        secret,
    }
}

fn sunk() -> Vec<Sunk> {
    let named = "username=\"mallory,";
    let blocks = format!("{},{}", short_block(1700), short_block(3200));
    let token = reaching(
        format!("{}{named}glpat-", lines(6900)),
        MIXED,
        PREVIEW_WINDOW - 8,
    );
    let kelvin = format!("@\n{}", "\u{212a}".repeat(100));
    let phrase = " one two three four five six seven eight nine ten eleven";
    let glued = format!("@\nnest12345678:AA{}", cycled(MIXED, 33));
    let words = "correct horse battery ".repeat(200);
    let key = cycled(MIXED, 40);
    vec![
        Sunk {
            what: "a closing quote inside a find of the window",
            deny: String::new(),
            before: lines(5000),
            text: format!(
                "{}{named}aws_secret_access_key : \"{key} {words}\"\nend\n",
                lines(5000)
            ),
            secret: "\"mallory,".to_string(),
        },
        Sunk {
            what: "a closing quote inside a value left open at the window's end",
            deny: String::new(),
            before: lines(5000),
            text: format!("{}{named}password='horse \" {words}'\"\nend\n", lines(5000)),
            secret: "\"mallory,".to_string(),
        },
        Sunk {
            what: "a second key block that ends beyond the window",
            deny: String::new(),
            before: lines(5000),
            text: format!("{}{named}{blocks}\"\nend\n", lines(5000)),
            secret: "\"mallory,".to_string(),
        },
        Sunk {
            what: "a denied phrase over a line break at the window's end",
            deny: "falcon\nnest".to_string(),
            before: lines(6900),
            text: format!("{token},falcon\nnest\"\n{}", lines(500)),
            secret: "\"mallory,".to_string(),
        },
        sunk_url(
            "a denied word that starts with the line break",
            "\nnest".to_string(),
            PREVIEW_WINDOW - 3,
            "@\nnest",
        ),
        sunk_url(
            "a denied word that takes three times its bytes in the text",
            format!("\n{}", "k".repeat(100)),
            PREVIEW_WINDOW - 200,
            &kelvin,
        ),
        sunk_url(
            "a denied phrase of many gaps over the window's end",
            phrase.to_string(),
            PREVIEW_WINDOW - 50,
            &format!("@{phrase}"),
        ),
        sunk_url(
            "a denied word made whole by a token beyond the window",
            "\nnest".to_string(),
            PREVIEW_WINDOW - 36,
            &glued,
        ),
    ]
}

#[test]
fn a_preview_trusts_no_line_break_gap_or_quote_inside_what_the_whole_redaction_hides() {
    let mut held = Held::default();
    for case in sunk() {
        let config = RedactConfig {
            deny: Some(case.deny)
                .filter(|word| !word.is_empty())
                .into_iter()
                .collect(),
            home: Some("/srv/alice".to_string()),
            user: Some("alice".to_string()),
            ..RedactConfig::default()
        };
        let shown = held.hold(case.what, &case.text, &config);
        held.hides(case.what, &shown, &case.secret);
        let kept = case.before.trim_end();
        assert!(shown.preview.starts_with(kept), "{}", case.what);
    }
    held.done();
}
