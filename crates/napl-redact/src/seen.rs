use std::cell::OnceCell;

const DOTTED_RUN: usize = 27;
const ENTROPY_RUN: usize = 32;
const CARD_RUN: usize = 13;

const CREDENTIAL_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "privatekey",
    "private_key",
    "private-key",
    "signingkey",
    "signing_key",
    "signing-key",
    "accesskey",
    "access_key",
    "access-key",
    "authkey",
    "auth_key",
    "auth-key",
    "credential",
];

const USERNAME_KEYS: &[&str] = &[
    "username",
    "user_name",
    "login",
    "userid",
    "user_id",
    "accountname",
    "account_name",
];

pub struct Seen<'a> {
    text: &'a str,
    folded: OnceCell<String>,
}

fn fold(ch: char) -> char {
    match ch {
        '\u{17f}' => 's',
        '\u{212a}' => 'k',
        _ => ch.to_ascii_lowercase(),
    }
}

impl<'a> Seen<'a> {
    pub fn new(text: &'a str) -> Self {
        Seen {
            text,
            folded: OnceCell::new(),
        }
    }

    pub fn text(&self) -> &'a str {
        self.text
    }

    fn folded(&self) -> &str {
        self.folded
            .get_or_init(|| self.text.chars().map(fold).collect())
    }
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
}

fn assigns(folded: &str, keys: &[&str]) -> bool {
    let bytes = folded.as_bytes();
    let back_while = |from: usize, held: fn(u8) -> bool| {
        from - bytes[..from]
            .iter()
            .rev()
            .take_while(|byte| held(**byte))
            .count()
    };
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| matches!(byte, b':' | b'='))
        .any(|(at, _)| {
            let mut end = back_while(at, |byte| matches!(byte, b' ' | b'\t'));
            if end > 0 && matches!(bytes[end - 1], b'"' | b'\'') {
                end -= 1;
            }
            let start = back_while(end, name_byte);
            let name = &folded[start..end];
            keys.iter().any(|key| name.contains(key))
        })
}

pub fn aws_label(seen: &Seen) -> bool {
    seen.folded().contains("aws")
}

pub fn credential_assignment(seen: &Seen) -> bool {
    assigns(seen.folded(), CREDENTIAL_KEYS)
}

pub fn username_assignment(seen: &Seen) -> bool {
    assigns(seen.folded(), USERNAME_KEYS)
}

pub fn dotted_token(seen: &Seen) -> bool {
    let longest = seen
        .text()
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
        .map(str::len)
        .max()
        .unwrap_or(0);
    longest >= DOTTED_RUN && seen.text().contains('.')
}

pub fn mixed_run(seen: &Seen) -> bool {
    seen.text()
        .split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '_' | '-')))
        .any(|run| {
            run.len() >= ENTROPY_RUN
                && run.bytes().any(|byte| byte.is_ascii_uppercase())
                && run.bytes().any(|byte| byte.is_ascii_lowercase())
                && run.bytes().any(|byte| byte.is_ascii_digit())
        })
}

pub fn address(seen: &Seen) -> bool {
    seen.text().as_bytes().windows(3).any(|near| {
        near[1] == b'@'
            && (near[0].is_ascii_alphanumeric()
                || matches!(near[0], b'.' | b'_' | b'%' | b'+' | b'-'))
            && near[2].is_ascii_alphanumeric()
    })
}

pub fn plus_digits(seen: &Seen) -> bool {
    seen.text()
        .as_bytes()
        .windows(2)
        .any(|near| near[0] == b'+' && near[1].is_ascii_digit())
}

pub fn grouped_phone(seen: &Seen) -> bool {
    seen.text().as_bytes().windows(8).any(|near| {
        matches!(near[3], b' ' | b'.' | b'-')
            && near[..3].iter().all(u8::is_ascii_digit)
            && near[4..].iter().all(u8::is_ascii_digit)
    })
}

pub fn card_digits(seen: &Seen) -> bool {
    let bytes = seen.text().as_bytes();
    let grouped = bytes.windows(9).any(|near| {
        matches!(near[4], b' ' | b'-')
            && near[..4].iter().all(u8::is_ascii_digit)
            && near[5..].iter().all(u8::is_ascii_digit)
    });
    grouped
        || bytes
            .split(|byte| !byte.is_ascii_digit())
            .any(|run| run.len() >= CARD_RUN)
}
