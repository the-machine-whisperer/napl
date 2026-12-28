use crate::check::{placeholder_like, token_checksum_ok};
use crate::engine::{needing, spec, Edge, Needs, Spec};
use crate::hit::Tier;
use crate::seen;

const GITHUB_ENTROPY: usize = 30;

fn github_checksum_holds(text: &str, start: usize, end: usize) -> bool {
    token_checksum_ok(&text[start + 4..end], GITHUB_ENTROPY)
}

fn github_checksum_fails(text: &str, start: usize, end: usize) -> bool {
    !github_checksum_holds(text, start, end)
}

fn url_password_is_real(text: &str, start: usize, end: usize) -> bool {
    let url = &text[start..end];
    let userinfo = url
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('@'))
        .map(|(userinfo, _)| userinfo);
    userinfo
        .and_then(|userinfo| userinfo.split_once(':'))
        .is_some_and(|(_, password)| !placeholder_like(password))
}

pub const SPECS: &[Spec] = &[
    needing(
        Needs::AnyOf(&["AKIA", "ASIA", "ABIA", "ACCA", "AGPA", "AIDA", "AIPA", "ANPA", "ANVA", "AROA", "APKA"]),
        spec(
            "aws-access-key-id",
            Tier::High,
            "(?:AKIA|ASIA|ABIA|ACCA|AGPA|AIDA|AIPA|ANPA|ANVA|AROA|APKA)[0-9A-Z]{16}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    needing(
        Needs::Check(seen::aws_label),
        spec(
            "aws-secret-access-key",
            Tier::High,
            r#"(?i)aws_?secret_?(?:access_?)?key[ \t]*[:=][ \t]*["']?[A-Za-z0-9/+]{40}"#,
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["AIza"]),
        spec(
            "gcp-api-key",
            Tier::High,
            "AIza[0-9A-Za-z_-]{35}",
            Edge::Word,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&["DefaultEndpointsProtocol="]),
        spec(
            "azure-storage-connection-string",
            Tier::High,
            "DefaultEndpointsProtocol=https?;AccountName=[a-z0-9]{3,24};AccountKey=[A-Za-z0-9+/]{86}==(?:;EndpointSuffix=[A-Za-z0-9.-]+)?",
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["_v1_"]),
        spec(
            "digitalocean-token",
            Tier::High,
            "do[opr]_v1_[a-f0-9]{64}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    Spec {
        needs: Needs::AnyOf(&["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]),
        accept: github_checksum_holds,
        ..spec(
            "github-token",
            Tier::High,
            "gh[pousr]_[A-Za-z0-9]{36}",
            Edge::Word,
            Edge::Word,
        )
    },
    Spec {
        needs: Needs::AnyOf(&["ghp_", "gho_", "ghu_", "ghs_", "ghr_"]),
        accept: github_checksum_fails,
        ..spec(
            "github-token-unchecked",
            Tier::Medium,
            "gh[pousr]_[A-Za-z0-9]{36}",
            Edge::Word,
            Edge::Word,
        )
    },
    needing(
        Needs::AnyOf(&["github_pat_"]),
        spec(
            "github-fine-grained-pat",
            Tier::High,
            "github_pat_[A-Za-z0-9]{22}_[A-Za-z0-9]{59}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    needing(
        Needs::AnyOf(&["glpat-"]),
        spec(
            "gitlab-pat",
            Tier::High,
            "glpat-[A-Za-z0-9_-]{20,}",
            Edge::Word,
            Edge::Open,
        ),
    ),
    Spec {
        needs: Needs::AnyOf(&["npm_"]),
        accept: github_checksum_holds,
        ..spec(
            "npm-access-token",
            Tier::High,
            "npm_[A-Za-z0-9]{36}",
            Edge::Word,
            Edge::Word,
        )
    },
    Spec {
        needs: Needs::AnyOf(&["npm_"]),
        accept: github_checksum_fails,
        ..spec(
            "npm-access-token-unchecked",
            Tier::Medium,
            "npm_[A-Za-z0-9]{36}",
            Edge::Word,
            Edge::Word,
        )
    },
    needing(
        Needs::AnyOf(&["xox"]),
        spec(
            "slack-token",
            Tier::High,
            "xox[abeoprs]-[0-9]{9,13}(?:-[0-9]{9,13}){1,2}-[A-Za-z0-9]{24,48}",
            Edge::Word,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&["hooks.slack.com/services/"]),
        spec(
            "slack-webhook-url",
            Tier::High,
            r"https://hooks\.slack\.com/services/T[A-Z0-9]{8,12}/B[A-Z0-9]{8,12}/[A-Za-z0-9]{24}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    needing(
        Needs::Check(seen::dotted_token),
        spec(
            "discord-bot-token",
            Tier::High,
            r"[MNO][A-Za-z0-9_-]{23,25}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,38}",
            Edge::Url,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&[":AA"]),
        spec(
            "telegram-bot-token",
            Tier::High,
            "[0-9]{8,10}:AA[A-Za-z0-9_-]{33}",
            Edge::Open,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&["k_live_"]),
        spec(
            "stripe-live-key",
            Tier::High,
            "[rs]k_live_[A-Za-z0-9]{24,}",
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["whsec_"]),
        spec(
            "stripe-webhook-secret",
            Tier::High,
            "whsec_[A-Za-z0-9]{32,}",
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["sq0"]),
        spec(
            "square-access-token",
            Tier::High,
            "sq0(?:atp-[A-Za-z0-9_-]{22}|csp-[A-Za-z0-9_-]{43})",
            Edge::Word,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&["eyJ"]),
        spec(
            "jwt",
            Tier::High,
            r"(?i:authorization:[ \t]*bearer[ \t]+)?eyJ[A-Za-z0-9_-]{16,}\.eyJ[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}",
            Edge::Word,
            Edge::Url,
        ),
    ),
    needing(
        Needs::AnyOf(&["PRIVATE KEY"]),
        spec(
            "private-key-block",
            Tier::High,
            r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----[\s\S]*?-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----",
            Edge::Open,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["PRIVATE KEY"]),
        spec(
            "private-key-header",
            Tier::High,
            "-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----",
            Edge::Open,
            Edge::Open,
        ),
    ),
    Spec {
        needs: Needs::AnyOf(&["://"]),
        accept: url_password_is_real,
        ..spec(
            "database-url",
            Tier::High,
            r#"(?i)(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|rediss?|amqps?)://[^\s:@/'"<>]+:[^\s@/'"<>]+@[^\s/?#'"<>]+(?:/[^\s?#'"<>)]*)?(?:\?[^\s'"<>)]*)?"#,
            Edge::Word,
            Edge::Open,
        )
    },
    needing(
        Needs::AnyOf(&["sk-ant-"]),
        spec(
            "anthropic-api-key",
            Tier::High,
            "sk-ant-(?:api|admin)[0-9]{2}-[A-Za-z0-9_-]{80,}",
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["T3BlbkFJ"]),
        spec(
            "openai-api-key",
            Tier::High,
            "sk-(?:(?:proj|svcacct|admin)-)?[A-Za-z0-9_-]{16,}T3BlbkFJ[A-Za-z0-9_-]{16,}",
            Edge::Word,
            Edge::Open,
        ),
    ),
    needing(
        Needs::AnyOf(&["hf_"]),
        spec(
            "huggingface-token",
            Tier::High,
            "hf_[A-Za-z0-9]{34}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    needing(
        Needs::AnyOf(&["gsk_"]),
        spec(
            "groq-api-key",
            Tier::High,
            "gsk_[A-Za-z0-9]{52}",
            Edge::Word,
            Edge::Word,
        ),
    ),
    needing(
        Needs::AnyOf(&["sk-or-v1-"]),
        spec(
            "openrouter-api-key",
            Tier::High,
            "sk-or-v1-[a-f0-9]{64}",
            Edge::Word,
            Edge::Word,
        ),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_templated_or_example_password_in_a_database_url_is_not_a_secret() {
        for url in [
            "postgres://${USER}:${PASSWORD}@host/db",
            "postgres://app:password@localhost/db",
            "mysql://root:$DB_PASS@db.internal/app",
        ] {
            assert!(!url_password_is_real(url, 0, url.len()), "{url}");
        }
        let real = "postgres://app:Zq81xLmPt0Vr5Ws@db.internal/app";
        assert!(url_password_is_real(real, 0, real.len()));
    }

    #[test]
    fn every_rule_name_is_unique_and_every_pattern_compiles() {
        let mut names: Vec<&str> = SPECS.iter().map(|spec| spec.rule).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before);
        for pattern in crate::engine::compile(SPECS) {
            assert!(!pattern.regex().as_str().is_empty(), "{}", pattern.rule());
        }
    }
}
