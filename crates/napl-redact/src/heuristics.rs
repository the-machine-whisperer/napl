use crate::check::{ascending_run, placeholder_like, shannon_entropy};
use crate::engine::{spec, Edge, Needs, Spec};
use crate::hit::Tier;
use crate::seen;

const MIN_VALUE: usize = 8;
const MIN_RUN: usize = 32;
const MIN_ENTROPY: f64 = 4.2;
const MAX_SLASHES: usize = 2;
const NOT_CODE: &[char] = &['(', ')', '[', ']', '{', '}', '<', '>'];
const ALPHABET_RUN: usize = 8;
const NOT_A_RUN_START: &[&str] = &["base64,", "sha256-", "sha384-", "sha512-"];

fn plausible_secret_value(text: &str, start: usize, end: usize) -> bool {
    let value = &text[start..end];
    value.len() >= MIN_VALUE && !value.contains(NOT_CODE) && !placeholder_like(value)
}

fn has_every_character_class(run: &str) -> bool {
    run.bytes().any(|byte| byte.is_ascii_uppercase())
        && run.bytes().any(|byte| byte.is_ascii_lowercase())
        && run.bytes().any(|byte| byte.is_ascii_digit())
}

fn secret_looking_run(text: &str, start: usize, end: usize) -> bool {
    let run = text[start..end].trim_end_matches('=');
    let before = &text[..start];
    run.len() >= MIN_RUN
        && !NOT_A_RUN_START
            .iter()
            .any(|marker| before.ends_with(marker) || run.starts_with(marker))
        && run.matches('/').count() <= MAX_SLASHES
        && !ascending_run(run, ALPHABET_RUN)
        && has_every_character_class(run)
        && shannon_entropy(run) >= MIN_ENTROPY
}

pub const SPECS: &[Spec] = &[
    Spec {
        groups: &[1, 2, 3],
        needs: Needs::Check(seen::credential_assignment),
        accept: plausible_secret_value,
        ..spec(
            "credential-assignment",
            Tier::Medium,
            r#"(?i)[A-Za-z0-9_.-]*?(?:password|passwd|pwd|passphrase|secret|token|api[_-]?key|private[_-]?key|signing[_-]?key|access[_-]?key|auth[_-]?key|credentials?)(?:[_.-][A-Za-z0-9_.-]*)?["']?[ \t]*[:=][ \t]*(?:"([^"\r\n]{8,})"|'([^'\r\n]{8,})'|([^\s"'`,;]{8,}))"#,
            Edge::Open,
            Edge::Open,
        )
    },
    Spec {
        needs: Needs::Check(seen::mixed_run),
        accept: secret_looking_run,
        ..spec(
            "high-entropy-string",
            Tier::Medium,
            "[A-Za-z0-9+/_-]{32,}={0,2}",
            Edge::Open,
            Edge::Open,
        )
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_and_short_values_are_not_secret_values() {
        for refused in [
            "$SECRET_FROM_ENV",
            "<your-token-here>",
            "{{ vault.password }}",
            "********",
            "aaaaaaaaaaaa",
            "short",
            "changeme-now-please",
            "REDACTED-value",
            "c.len_utf16()",
            "tokens[index]",
            "Optional[str]",
            "lock_token(name)",
        ] {
            assert!(
                !plausible_secret_value(refused, 0, refused.len()),
                "{refused}"
            );
        }
        assert!(plausible_secret_value("Zq81xLmP", 0, 8));
    }

    #[test]
    fn a_run_needs_length_all_three_character_classes_and_entropy() {
        let varied = "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF";
        assert!(secret_looking_run(varied, 0, varied.len()));
        let hex = "0123456789abcdef0123456789abcdef0123456789abcdef";
        assert!(!secret_looking_run(hex, 0, hex.len()));
        let short = "aB3dE6gH9jK2mN5p";
        assert!(!secret_looking_run(short, 0, short.len()));
        let data = format!("data:image/png;base64,{varied}");
        assert!(!secret_looking_run(&data, 22, data.len()));
        let integrity = format!("sha512-{varied}");
        assert!(!secret_looking_run(&integrity, 0, integrity.len()));
        let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        assert!(!secret_looking_run(alphabet, 0, alphabet.len()));
    }
}
