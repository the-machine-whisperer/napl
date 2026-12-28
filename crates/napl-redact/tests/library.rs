use napl_redact::{load_config, redact, scan, RedactConfig};
use std::path::PathBuf;

fn api_key() -> String {
    format!("sk-ant-api03-{}AA", "aB3dE6gH9jK2mN5pQ8sT".repeat(5))
}

fn classes(text: &str, config: &RedactConfig) -> Vec<String> {
    scan(text, config)
        .into_iter()
        .map(|hit| hit.class)
        .collect()
}

fn workspace(name: &str, config: Option<&str>) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("redact-{name}"));
    std::fs::create_dir_all(root.join(".napl")).expect("the workspace is created");
    let path = root.join(".napl/redact.json");
    match config {
        Some(body) => std::fs::write(path, body).expect("the config is written"),
        None => {
            std::fs::remove_file(path).ok();
        }
    }
    root
}

#[test]
fn a_rationale_with_a_key_an_email_and_a_home_path_comes_back_clean_and_stays_clean() {
    let key = api_key();
    let rationale = format!(
        "Keep the module small. Jo ran it with {key}, mailed jo.doe@site.org and read /home/jodoe/x for it."
    );
    let config = RedactConfig::default();
    let first = redact(&rationale, &config);
    assert_eq!(
        first.text,
        "Keep the module small. Jo ran it with [redacted:secret], mailed [redacted:email] and read [redacted:home-path]/x for it."
    );
    assert_eq!(first.hits.len(), 3);
    assert_eq!(&rationale[first.hits[0].start..first.hits[0].end], key);
    let second = redact(&first.text, &config);
    assert_eq!(second.text, first.text);
    assert!(second.hits.is_empty(), "{:?}", second.hits);
}

#[test]
fn every_c11_class_is_reported_and_config_scrubs_home_user_and_denied_tokens() {
    let config = RedactConfig {
        deny: vec!["Project Falcon".to_string(), "acme".to_string()],
        home: Some("/srv/people/jodoe/".to_string()),
        user: Some("jodoe".to_string()),
        ..RedactConfig::default()
    };
    let text = format!(
        "{} then -----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY----- then aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF then jo@site.org then (415) 555-0132 then 4111 1111 1111 1111 then /srv/people/jodoe/x then JoDoe then PROJECT FALCON and acme-corp, not acmeville",
        api_key()
    );
    assert_eq!(
        classes(&text, &config),
        [
            "secret",
            "private-key",
            "high-entropy",
            "email",
            "phone",
            "card",
            "home-path",
            "username",
            "deny",
            "deny"
        ]
    );
    let clean = redact(&text, &config).text;
    assert!(
        clean.ends_with("and [redacted:deny]-corp, not acmeville"),
        "{clean}"
    );
    assert_eq!(redact(&clean, &config).text, clean);
}

#[test]
fn overlapping_hits_merge_and_markers_are_never_redacted_again() {
    let config = RedactConfig {
        deny: vec!["email".to_string(), "site".to_string()],
        ..RedactConfig::default()
    };
    let merged = redact("login: \"jo@site.org\"", &config);
    assert_eq!(merged.hits.len(), 1, "{:?}", merged.hits);
    assert_eq!(redact(&merged.text, &config).text, merged.text);
    let pieces = [
        "[redacted:email]",
        "[redacted:",
        "]",
        "@",
        "site.org",
        "jo",
        " ",
        "\"",
        "'",
        "=",
        ":",
        "/home/",
        "password",
        "login",
        "+44 ",
        "4111111111111111",
        "\u{e9}",
        "\u{1f600}",
        "\n",
        "eyJ",
        "postgres://",
        "-----BEGIN PRIVATE KEY-----",
        "-----END PRIVATE KEY-----",
        "email",
        "AKIAABCDEFGHIJKLMNOP",
    ];
    let mut state: usize = 7;
    for _ in 0..300 {
        let text: String = (0..12)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                pieces[(state >> 16) % pieces.len()]
            })
            .collect();
        let once = redact(&text, &config).text;
        assert_eq!(redact(&once, &config).text, once, "{text:?}");
    }
}

#[test]
fn load_config_reads_the_deny_list_and_refuses_a_bad_shape() {
    let absent = workspace("absent", None);
    assert_eq!(load_config(&absent), Ok(RedactConfig::default()));
    let good = workspace("good", Some(r#"{"v":1,"deny":["acme"]}"#));
    let loaded = load_config(&good).expect("the config loads");
    assert_eq!(loaded.deny, ["acme"]);
    assert_eq!((loaded.home, loaded.user), (None, None));
    for (index, bad) in [
        "[]",
        "{",
        r#"{"deny":[]}"#,
        r#"{"v":2,"deny":[]}"#,
        r#"{"v":1}"#,
        r#"{"v":1,"deny":"acme"}"#,
        r#"{"v":1,"deny":[""]}"#,
        r#"{"v":1,"deny":[],"allow":[]}"#,
    ]
    .iter()
    .enumerate()
    {
        let root = workspace(&format!("bad-{index}"), Some(bad));
        assert!(load_config(&root).is_err(), "{bad}");
    }
}
