mod common;
#[path = "common/repo.rs"]
mod repo;

use common::{display, napl_source, rust_candidate, scratch, write};
use napl::review::{decision_json, policy_subject, record_policy_decision};
use repo::{run, NAPL, PRICING, PROMPT};
use serde_json::Value;

const KEY: &str = "AKIAQ7ZRN2PMV4XWT6LB";

#[test]
fn s1_add_warns_about_a_secret_in_the_prompt_it_reads_and_stages_as_before() {
    let dir = scratch("s1-add");
    let ws = repo::workspace(&dir.root, "");
    write(&ws.join(PROMPT), &format!("{PRICING}\nThe key is {KEY}.\n"));
    napl_source(&ws, "leaf", &[], &format!("# leaf\n\nThe key is {KEY}."));
    let candidate = display(&rust_candidate(&dir, "c", "leaf", "pub fn one() {}\n"));
    for (args, path) in [
        (vec!["add", "--module", "pricing", "--check"], PROMPT),
        (vec!["add", "--module", "pricing"], PROMPT),
        (vec!["add", PROMPT], PROMPT),
        (
            vec!["add", &candidate, "--module", "leaf", "--no-verify"],
            "crates/leaf/leaf.napl",
        ),
    ] {
        let output = run(&ws, NAPL, &args, &[], "");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(0), "{args:?} {said}");
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["findings"][0]["code"], "secret-in-spec", "{said}");
        assert_eq!(body["findings"][0]["path"], path);
        assert_eq!(body["findings"][0]["rule"], "aws-access-key-id");
        assert!(!said.contains(&KEY[..8]), "{said}");
    }
}

#[test]
fn y2_a_refused_value_in_the_policy_in_force_does_not_weaken_it() {
    let dir = scratch("y2-held");
    let ws = repo::workspace(&dir.root, "");
    let decide = |policy: &str, who: &str| {
        write(&ws.join(".napl/policy.json"), policy);
        let subject = policy_subject(Some(policy.as_bytes()));
        let decision = decision_json(&subject, "approved", who, "tty", None);
        record_policy_decision(&ws, &subject, &decision).unwrap().1
    };
    assert!(decide(
        r#"{"v":1,"review":{"viaPr":true,"approvers":["principal:lead"]}}"#,
        "someone"
    ));
    assert!(!decide(r#"{"v":1}"#, "someone"));
    assert!(decide(r#"{"v":1}"#, "lead"));
}
