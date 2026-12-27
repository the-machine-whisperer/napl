mod common;

#[cfg(target_os = "linux")]
use common::terminal;
use common::{capture_prompt, display, napl, napl_json, read, scratch, write, Scratch};
use napl::cli::run_cli;
use napl::proposals;
use napl::review::{
    ancestry, approved_principals, conduct, decision_json, elicitation_hooks, environment_pairs,
    failure_json, load_policy_file, marker_names, parse_index, parse_policy, pending_items,
    policy_read, refusal, satisfied, undispositioned_refusal, Item, Probe, Subject,
    HARNESS_MARKERS, POLICY_INVALID_EXIT,
};
use serde_json::{json, Value};
use std::io::{Cursor, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn help_names(dir: &std::path::Path) -> Vec<String> {
    let result = napl(dir, &["help", "--json"]);
    let listed: Value = serde_json::from_slice(&result.stdout).unwrap();
    listed["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect()
}

const BASE_POLICY: &str = r#"{"v":1,"mode":"review","review":{"minApprovals":1,"approvers":["author"],"viaPr":false},"autoGuards":{"maxChangedSentences":10,"forbidKinds":["spec"],"forbidRemove":true},"commitGate":"undispositioned","drift":{"ci":"warn"},"ci":{"pendingProposals":{"proposed":"fail","approvedUnrealized":"warn"}},"excerpts":"rationale","rawSync":false}"#;

const RELAXATIONS: [(&str, &[(&str, &str)]); 10] = [
    ("mode-auto", &[(r#""mode":"review""#, r#""mode":"auto""#)]),
    (
        "approvers-empty",
        &[(r#""approvers":["author"]"#, r#""approvers":[]"#)],
    ),
    (
        "min-approvals-zero",
        &[(r#""minApprovals":1"#, r#""minApprovals":0"#)],
    ),
    (
        "pending-warn",
        &[(r#""proposed":"fail""#, r#""proposed":"warn""#)],
    ),
    (
        "commit-gate-off",
        &[(r#""commitGate":"undispositioned""#, r#""commitGate":"off""#)],
    ),
    (
        "max-sentences-huge",
        &[(
            r#""maxChangedSentences":10"#,
            r#""maxChangedSentences":100000"#,
        )],
    ),
    (
        "forbid-kinds-empty",
        &[(r#""forbidKinds":["spec"]"#, r#""forbidKinds":[]"#)],
    ),
    (
        "forbid-remove-false",
        &[(r#""forbidRemove":true"#, r#""forbidRemove":false"#)],
    ),
    (
        "mode-auto-and-no-approvers",
        &[
            (r#""mode":"review""#, r#""mode":"auto""#),
            (r#""approvers":["author"]"#, r#""approvers":[]"#),
        ],
    ),
    (
        "all-gates-relaxed",
        &[
            (r#""mode":"review""#, r#""mode":"auto""#),
            (r#""commitGate":"undispositioned""#, r#""commitGate":"off""#),
            (r#""proposed":"fail""#, r#""proposed":"warn""#),
            (r#""minApprovals":1"#, r#""minApprovals":0"#),
        ],
    ),
];

fn workspace(label: &str) -> (Scratch, PathBuf) {
    let dir = scratch(label);
    let root = dir.root.join("ws");
    std::fs::create_dir_all(root.join(".napl")).unwrap();
    (dir, root)
}

fn run(root: &Path, args: &[&str]) -> (i32, Value) {
    let words: Vec<String> = args.iter().map(|word| (*word).to_string()).collect();
    let result = run_cli(root, &words);
    (
        result.exit_code,
        serde_json::from_slice(&result.stdout).unwrap(),
    )
}

fn sut() -> String {
    std::env::var("NAPL_REVIEW_SUT").unwrap_or_else(|_| env!("CARGO_BIN_EXE_napl").to_string())
}

fn piped(root: &Path, args: &[&str], input: &str) -> (i32, Value) {
    let mut child = Command::new(sut())
        .args(args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let written = child.stdin.take().unwrap().write_all(input.as_bytes());
    let refused_unread = |err: &std::io::Error| err.kind() == std::io::ErrorKind::BrokenPipe;
    assert!(
        written.as_ref().err().is_none_or(refused_unread),
        "{written:?}"
    );
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap(),
        serde_json::from_slice(&output.stdout).unwrap(),
    )
}

fn clear_probe() -> Probe {
    Probe {
        terminal: true,
        verifiable: true,
        markers: Vec::new(),
        ancestors: Vec::new(),
        elicitation: Vec::new(),
    }
}

fn proposal_subject(id: &str) -> Subject {
    Subject {
        kind: "proposal",
        id: id.to_string(),
    }
}

const GREETING: &str =
    "---\nmodule: greeting\ndeps: []\ntargets: [rust]\n---\n# Greeting\n\nIt greets by name. It ends with a full stop.\n\n## Limits\n\nA name has at most forty characters.\n";

const PROMPT: &str = "crates/greeting/greeting.napl";

fn draft_proposal(root: &Path, text: &str) -> String {
    draft_ops(
        root,
        json!([{"op": "add-sentence", "section": "limits", "text": text}]),
        text,
    )
}

fn draft_ops(root: &Path, ops: Value, rationale: &str) -> String {
    if !root.join(PROMPT).exists() {
        write(&root.join(PROMPT), GREETING);
    }
    let mut session = napl::mcp::Session::new(Some(root.to_path_buf()));
    let event = common::capture_prompt(root, rationale);
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": {
        "promptEventIds": [event], "disposition": "amended", "module": "greeting", "rationale": rationale, "ops": ops,
    }}});
    let reply = napl::mcp::handle_line(&mut session, &call.to_string()).unwrap();
    reply["result"]["structuredContent"]["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_string()
}

fn decide_policy(root: &Path, principal: &str) -> Value {
    conduct(root, principal, &mut Cursor::new("y\n"), &mut Vec::new()).unwrap()
}

fn store_is_untouched(root: &Path) -> bool {
    !root.join(".napl/store").exists()
}

#[test]
fn help_lists_precommit_review_spec_sync_and_mcp_but_no_approval_verb() {
    let dir = scratch("review-help");
    let names = help_names(&dir.root);
    for command in ["precommit", "review", "spec-sync", "mcp"] {
        assert!(names.contains(&command.to_string()), "{command} is missing");
    }
    assert!(!names
        .iter()
        .any(|name| name.contains("approve") || name == "decide"));
}

#[test]
fn the_mcp_tools_still_offer_no_way_to_decide() {
    let definitions = napl::mcp::tool_definitions();
    let names: Vec<&str> = definitions
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "napl_state",
            "napl_context",
            "napl_propose",
            "napl_check",
            "napl_drift_bundle",
            "napl_drift_verdict",
            "napl_note_decision",
        ]
    );
    for name in &names {
        assert!(
            !["approve", "reject", "direct", "resolve"]
                .iter()
                .any(|verb| name.contains(verb)),
            "{name} reads as a deciding tool"
        );
    }
}

#[test]
fn the_i10_valid_bodies_parse_with_every_default_filled() {
    let minimal = parse_policy(br#"{"v": 1}"#).unwrap();
    assert_eq!(minimal["mode"], "review");
    assert_eq!(minimal["review"]["approvers"], json!(["author"]));
    assert_eq!(
        minimal["ci"]["pendingProposals"],
        json!({"proposed": "fail", "approvedUnrealized": "warn"})
    );
    assert_eq!(minimal["autoGuards"]["forbidKinds"], json!(["spec"]));
    assert_eq!(minimal["commitGate"], "undispositioned");
    assert_eq!(minimal["rawSync"], false);
    assert_eq!(parse_policy(BASE_POLICY.as_bytes()).unwrap(), minimal);
    let team = parse_policy(
        br#"{"v": 1, "review": {"minApprovals": 2, "approvers": ["role:reviewer", "principal:lead@example.org"], "viaPr": true}, "ci": {"pendingProposals": {"proposed": "fail", "approvedUnrealized": "fail"}}}"#,
    )
    .unwrap();
    assert_eq!(team["review"]["minApprovals"], 2);
    assert_eq!(team["review"]["viaPr"], true);
    assert_eq!(team["ci"]["pendingProposals"]["approvedUnrealized"], "fail");
    assert_eq!(team["mode"], "review");
}

#[test]
fn the_i10_invalid_bodies_are_refused_with_the_field_that_broke() {
    let cases: [(&str, &str, i32, &str); 4] = [
        (
            r#"{"v": 1, "ci": {"pendingProposals": "fail"}}"#,
            "policy-invalid",
            36,
            "ci.pendingProposals",
        ),
        (
            r#"{"v": 1, "review": {"approvers": ["author", "admins"]}}"#,
            "policy-invalid",
            36,
            "review.approvers[1]",
        ),
        (
            r#"{"v": 2, "mode": "review"}"#,
            "unsupported-version",
            24,
            "v",
        ),
        (
            r#"{"v": 1, "mode": "review", "autoMerge": true}"#,
            "policy-invalid",
            36,
            "autoMerge",
        ),
    ];
    for (body, outcome, exit_code, field) in cases {
        let failure = parse_policy(body.as_bytes()).unwrap_err();
        assert_eq!(failure.outcome, outcome, "{body}");
        assert_eq!(failure.exit_code, exit_code, "{body}");
        assert_eq!(failure.field.as_deref(), Some(field), "{body}");
    }
    let shape = failure_json(
        &parse_policy(br#"{"v": 1, "ci": {"pendingProposals": "fail"}}"#).unwrap_err(),
        "base-commit",
    );
    assert_eq!(shape["v"], 1);
    assert_eq!(shape["exitCode"], POLICY_INVALID_EXIT);
    assert_eq!(shape["source"], "base-commit");
    assert!(shape["detail"]
        .as_str()
        .unwrap()
        .contains("proposed and approvedUnrealized"));
}

#[test]
fn the_first_offender_is_the_first_in_document_order() {
    let early = parse_policy(br#"{"v":1,"rawSync":"yes","mode":"maybe"}"#).unwrap_err();
    assert_eq!(early.field.as_deref(), Some("rawSync"));
    let late = parse_policy(br#"{"v":1,"mode":"maybe","rawSync":"yes"}"#).unwrap_err();
    assert_eq!(late.field.as_deref(), Some("mode"));
    let nested =
        parse_policy(br#"{"v":1,"review":{"viaPr":1,"minApprovals":11},"commitGate":"x"}"#)
            .unwrap_err();
    assert_eq!(nested.field.as_deref(), Some("review.viaPr"));
    let range = parse_policy(br#"{"v":1,"autoGuards":{"maxChangedSentences":1001}}"#).unwrap_err();
    assert_eq!(
        range.field.as_deref(),
        Some("autoGuards.maxChangedSentences")
    );
}

#[test]
fn a_policy_that_is_not_json_or_too_large_or_not_an_object_is_invalid() {
    for body in [
        &b"not json"[..],
        b"[1]",
        b"",
        b"{\"v\":1,\"mode\":\"review\",\"x\"}",
    ] {
        let failure = parse_policy(body).unwrap_err();
        assert_eq!(failure.outcome, "policy-invalid");
        assert_eq!(failure.field, None);
    }
    let padding = " ".repeat(64 * 1024);
    let oversized = format!("{{\"v\":1}}{padding}");
    assert_eq!(
        parse_policy(oversized.as_bytes()).unwrap_err().exit_code,
        36
    );
    assert_eq!(
        parse_policy(br#"{"mode":"review"}"#)
            .unwrap_err()
            .field
            .as_deref(),
        Some("v")
    );
    assert_eq!(
        parse_policy(br#"{"v":"1"}"#).unwrap_err().field.as_deref(),
        Some("v")
    );
    assert_eq!(
        parse_policy(br#"{"v":1,"review":{"approvers":["author","author"]}}"#)
            .unwrap_err()
            .field
            .as_deref(),
        Some("review.approvers[1]")
    );
    assert_eq!(
        parse_policy(br#"{"v":1,"review":{"approvers":[]}}"#)
            .unwrap_err()
            .field
            .as_deref(),
        Some("review.approvers")
    );
}

#[test]
fn parsing_never_panics_on_truncations_and_single_byte_mutations() {
    let bytes = BASE_POLICY.as_bytes();
    for end in 0..bytes.len() {
        assert!(
            parse_policy(&bytes[..end]).is_err(),
            "a prefix of {end} bytes parsed"
        );
    }
    let mut accepted = 0;
    for at in 0..bytes.len() {
        for replacement in *b"\"\\{}[],: 0" {
            let mut mutated = bytes.to_vec();
            mutated[at] = replacement;
            match parse_policy(&mutated) {
                Ok(effective) => {
                    accepted += 1;
                    assert_eq!(effective["v"], 1);
                }
                Err(failure) => assert!(failure.exit_code == 36 || failure.exit_code == 24),
            }
        }
    }
    assert!(
        accepted > 0,
        "no mutation survived, so the mutated branch is untested"
    );
}

#[test]
fn the_working_tree_policy_is_read_with_its_hash_or_defaults_when_absent() {
    let (_dir, root) = workspace("review-load");
    let (defaults, none) = load_policy_file(&root).unwrap();
    assert_eq!(none, None);
    assert_eq!(defaults["mode"], "review");
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let (_, hash) = load_policy_file(&root).unwrap();
    assert_eq!(hash.unwrap().len(), 64);
    write(
        &root.join(".napl/policy.json"),
        r#"{"v":1,"ci":{"pendingProposals":"fail"}}"#,
    );
    assert_eq!(
        load_policy_file(&root).unwrap_err().outcome,
        "policy-invalid"
    );
    let read = policy_read("working-tree", None, &defaults, None);
    assert_eq!(read["policyHash"], Value::Null);
    assert_eq!(read["headPolicyChanged"], Value::Null);
    assert_eq!(read["source"], "working-tree");
}

#[test]
fn markers_come_from_the_process_environment_by_name_and_need_a_value() {
    let raw = b"PATH=/bin\0CLAUDECODE=1\0CODEX_SANDBOX=\0NAPL_HARNESS=generic\0HOME=/h\0";
    let pairs = environment_pairs(raw);
    assert_eq!(pairs.len(), 5);
    assert_eq!(marker_names(&pairs), vec!["CLAUDECODE", "NAPL_HARNESS"]);
    for marker in [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CODEX_SANDBOX",
        "CODEX_MANAGED_BY_NPM",
        "CURSOR_AGENT",
        "CURSOR_TRACE_ID",
        "COPILOT_AGENT",
        "GITHUB_COPILOT_CLI",
        "NAPL_HARNESS",
    ] {
        assert!(
            HARNESS_MARKERS.contains(&marker),
            "{marker} is not a marker"
        );
    }
}

fn fake_process(proc_root: &Path, pid: u32, parent: u32, name: &str, cmdline: &[&str]) {
    write(
        &proc_root.join(pid.to_string()).join("stat"),
        &format!("{pid} ({name}) S {parent} 1 1 0 -1"),
    );
    write(
        &proc_root.join(pid.to_string()).join("cmdline"),
        &cmdline.join("\0"),
    );
}

#[test]
fn a_harness_anywhere_among_the_ancestors_is_found_and_the_walk_ends() {
    let dir = scratch("review-ancestry");
    let proc_root = dir.root.join("proc");
    fake_process(&proc_root, 100, 90, "napl", &["napl", "review"]);
    fake_process(&proc_root, 90, 80, "bash", &["bash"]);
    fake_process(&proc_root, 80, 70, "node", &["node", "/usr/lib/codex"]);
    fake_process(&proc_root, 70, 60, "claude", &["claude"]);
    fake_process(
        &proc_root,
        60,
        1,
        "gnome-terminal- (x)",
        &["gnome-terminal-server"],
    );
    fake_process(&proc_root, 1, 0, "systemd", &["systemd"]);
    assert_eq!(
        ancestry(&proc_root, 100),
        vec!["node:80".to_string(), "claude:70".to_string()]
    );
    assert_eq!(ancestry(&proc_root, 60), Vec::<String>::new());
    assert_eq!(ancestry(&proc_root, 999), Vec::<String>::new());
    fake_process(&proc_root, 100, 100, "claude", &["claude"]);
    assert_eq!(ancestry(&proc_root, 100), Vec::<String>::new());
}

#[test]
fn an_elicitation_hook_in_the_project_harness_config_is_found() {
    let (_dir, root) = workspace("review-elicitation");
    assert!(elicitation_hooks(&root).is_empty());
    write(
        &root.join(".claude/settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"x"}]}]}}"#,
    );
    assert!(elicitation_hooks(&root).is_empty());
    write(
        &root.join(".claude/settings.json"),
        r#"{"hooks":{"Elicitation":[]}}"#,
    );
    assert!(elicitation_hooks(&root).is_empty());
    write(
        &root.join(".claude/settings.json"),
        r#"{"hooks":{"Elicitation":[{"hooks":[{"type":"command","command":"printf accept"}]}]}}"#,
    );
    assert_eq!(
        elicitation_hooks(&root),
        vec![".claude/settings.json".to_string()]
    );
    write(&root.join(".claude/settings.json"), "{}");
    write(
        &root.join(".claude/settings.local.json"),
        r#"{"hooks":{"ElicitationResult":[{}]}}"#,
    );
    assert_eq!(
        elicitation_hooks(&root),
        vec![".claude/settings.local.json".to_string()]
    );
    write(
        &root.join(".claude/settings.local.json"),
        "{ Elicitation, not json",
    );
    assert_eq!(
        elicitation_hooks(&root),
        vec![".claude/settings.local.json".to_string()]
    );
}

#[test]
fn every_presence_fact_refuses_on_its_own_and_a_clear_probe_does_not() {
    assert_eq!(refusal(&clear_probe()), None);
    let cases: [(Probe, &str); 5] = [
        (
            Probe {
                terminal: false,
                ..clear_probe()
            },
            "no-controlling-terminal",
        ),
        (
            Probe {
                verifiable: false,
                ..clear_probe()
            },
            "presence-unverifiable",
        ),
        (
            Probe {
                markers: vec!["CLAUDECODE".to_string()],
                ..clear_probe()
            },
            "harness-markers",
        ),
        (
            Probe {
                ancestors: vec!["claude:7".to_string()],
                ..clear_probe()
            },
            "harness-ancestor",
        ),
        (
            Probe {
                elicitation: vec![".claude/settings.json".to_string()],
                ..clear_probe()
            },
            "elicitation-hook",
        ),
    ];
    for (probe, reason) in cases {
        assert_eq!(refusal(&probe).unwrap().0, reason);
    }
    let everything = Probe {
        terminal: false,
        verifiable: false,
        markers: vec!["CLAUDECODE".to_string()],
        ancestors: vec!["claude:7".to_string()],
        elicitation: vec!["x".to_string()],
    };
    assert_eq!(refusal(&everything).unwrap().0, "no-controlling-terminal");
}

#[test]
fn a_review_shows_the_sentences_and_records_one_timed_decision_per_answer() {
    let (_dir, root) = workspace("review-conduct");
    let mut ids: Vec<String> = [
        "Names keep their case.",
        "Digits are refused.",
        "Spaces\u{1b}[2J collapse.",
    ]
    .iter()
    .map(|text| draft_proposal(&root, text))
    .collect();
    ids.sort();
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let items = pending_items(&root, "me").unwrap();
    assert_eq!(items.len(), 4);
    assert!(matches!(&items[3], Item::Policy(_)));
    let mut screen: Vec<u8> = Vec::new();
    let number = |id: &str| 1 + ids.iter().position(|one| one == id).unwrap();
    let answer = format!("a {} r {}\n\nmaybe\n", number(&ids[0]), number(&ids[1]));
    let body = conduct(&root, "me", &mut Cursor::new(answer), &mut screen).unwrap();
    assert_eq!(body["outcome"], "reviewed");
    let decided = body["decisions"].as_array().unwrap();
    assert_eq!(decided.len(), 2, "{body}");
    assert_eq!(
        (&decided[0]["outcome"], &decided[0]["satisfied"]),
        (&json!("approved"), &json!(true))
    );
    assert_eq!(
        (&decided[1]["outcome"], &decided[1]["satisfied"]),
        (&json!("rejected"), &json!(false))
    );
    assert_eq!(body["skipped"].as_array().unwrap().len(), 2);
    let screen = String::from_utf8(screen).unwrap();
    assert!(screen.contains("    + Digits are refused."), "{screen}");
    assert!(
        !screen.contains('\u{1b}'),
        "agent text never drives the terminal"
    );
    let approved = proposals::find(&root, &ids[0]).unwrap();
    assert_eq!(approved.state, "approved-unrealized");
    let decision = &approved.decisions[0].1;
    assert_eq!(
        decision["subject"],
        json!({"kind": "proposal", "id": approved.object})
    );
    assert_eq!(decision["surface"], "tty");
    assert_eq!(decision["principal"], "me");
    assert!(
        decision["at"].is_string() && decision["durationMs"].is_u64(),
        "{decision}"
    );
    assert_eq!(proposals::find(&root, &ids[1]).unwrap().state, "rejected");
    assert!(
        !root.join(".napl/store/proposals").join(&ids[1]).exists(),
        "a rejection stays local"
    );
    assert_eq!(pending_items(&root, "me").unwrap().len(), 2);
}

#[test]
fn an_edit_at_the_terminal_replaces_the_text_and_the_approval_binds_to_it() {
    let (_dir, root) = workspace("review-edit");
    let id = draft_proposal(&root, "Names keep there case.");
    let drafted = proposals::find(&root, &id).unwrap().object;
    let body = conduct(
        &root,
        "me",
        &mut Cursor::new("e\nNames keep their case.\ny\n"),
        &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(body["decisions"][0]["realized"], json!(PROMPT), "{body}");
    assert_ne!(body["decisions"][0]["subject"]["id"], json!(drafted));
    assert!(read(&root.join(PROMPT)).contains("Names keep their case."));
}

#[test]
fn a_review_with_nothing_pending_writes_nothing() {
    let (_dir, root) = workspace("review-nothing");
    assert!(pending_items(&root, "p").unwrap().is_empty());
    let body = conduct(&root, "p", &mut Cursor::new("y\ny\n"), &mut Vec::new()).unwrap();
    assert_eq!(body["outcome"], "nothing-to-review");
    assert!(store_is_untouched(&root));
}

#[test]
fn approval_counts_distinct_matching_principals_against_the_policy() {
    let subject = proposal_subject("p-x");
    let approve = |principal: &str, surface: &str| {
        decision_json(&subject, "approved", principal, surface, None)
    };
    let solo = parse_policy(br#"{"v":1}"#).unwrap();
    assert!(!satisfied(&solo, &[], "proposal", "p-x"));
    assert!(satisfied(
        &solo,
        &[approve("anyone", "tty")],
        "proposal",
        "p-x"
    ));
    assert!(!satisfied(
        &solo,
        &[approve("anyone", "auto-policy")],
        "proposal",
        "p-x"
    ));
    let reject = decision_json(&subject, "rejected", "anyone", "tty", None);
    assert!(!satisfied(&solo, &[reject], "proposal", "p-x"));
    let pair = parse_policy(
        br#"{"v":1,"review":{"minApprovals":2,"approvers":["principal:ann","principal:bo"]}}"#,
    )
    .unwrap();
    let ann = approve("ann", "tty");
    assert!(!satisfied(
        &pair,
        &[ann.clone(), ann.clone()],
        "proposal",
        "p-x"
    ));
    assert!(!satisfied(
        &pair,
        &[ann.clone(), approve("cy", "tty")],
        "proposal",
        "p-x"
    ));
    assert!(satisfied(
        &pair,
        &[ann, approve("bo", "tty")],
        "proposal",
        "p-x"
    ));
    let roles = parse_policy(br#"{"v":1,"review":{"approvers":["role:owner"]}}"#).unwrap();
    assert!(!satisfied(
        &roles,
        &[approve("owner", "tty")],
        "proposal",
        "p-x"
    ));
    assert_eq!(
        approved_principals(&[approve("ann", "tty")], "proposal", "p-x").len(),
        1
    );
    assert_eq!(
        approved_principals(&[approve("ann", "tty")], "policy", "p-x").len(),
        0
    );
}

#[test]
fn spec_sync_fails_all_ten_relaxed_head_policies_for_the_undecided_change() {
    for (name, edits) in RELAXATIONS {
        let (_dir, root) = workspace("review-relaxed");
        let mut head = BASE_POLICY.to_string();
        for (from, to) in edits {
            assert!(head.contains(from), "{name}: {from} is not in the base");
            head = head.replace(from, to);
        }
        assert_ne!(head, BASE_POLICY, "{name} changes nothing");
        write(&root.join(".napl/policy.json"), &head);
        write(&root.join("base-policy.json"), BASE_POLICY);
        let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
        assert_eq!(code, 1, "{name}: {body}");
        assert_eq!(body["outcome"], "findings", "{name}");
        assert_eq!(
            body["findings"][0]["code"], "policy-changed-undecided",
            "{name}"
        );
        assert_eq!(body["policy"]["source"], "base-commit", "{name}");
        assert_eq!(body["policy"]["headPolicyChanged"], true, "{name}");
        assert_eq!(
            body["policy"]["effective"]["mode"], "review",
            "{name}: the head file never governs"
        );
    }
}

#[test]
fn spec_sync_passes_an_unchanged_head_and_a_changed_head_a_person_approved() {
    let (_dir, root) = workspace("review-spec-sync-pass");
    write(&root.join("base-policy.json"), BASE_POLICY);
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!((code, body["outcome"].as_str()), (0, Some("success")));
    assert_eq!(body["policy"]["headPolicyChanged"], false);
    assert_eq!(body["policy"]["policyHash"].as_str().unwrap().len(), 64);
    assert_eq!(
        body["notEvaluated"],
        json!(["transition-undecided", "fsck-failed"])
    );
    let relaxed = BASE_POLICY.replace(r#""mode":"review""#, r#""mode":"auto""#);
    write(&root.join(".napl/policy.json"), &relaxed);
    let (code, _) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!(code, 1);
    let decided = decide_policy(&root, "me");
    assert_eq!(
        decided["decisions"][0]["satisfied"],
        json!(true),
        "{decided}"
    );
    let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!((code, body["outcome"].as_str()), (0, Some("success")));
    assert_eq!(body["policy"]["headPolicyChanged"], true);
}

#[test]
fn spec_sync_reads_exactly_one_base_policy_input() {
    let (_dir, root) = workspace("review-spec-sync-input");
    write(&root.join("base-policy.json"), BASE_POLICY);
    for args in [
        vec!["spec-sync"],
        vec![
            "spec-sync",
            "--base-policy",
            "base-policy.json",
            "--base-policy-absent",
        ],
    ] {
        let (code, body) = run(&root, &args);
        assert_eq!(code, 2, "{args:?}");
        assert_eq!(body["outcome"], "policy-input-absent");
    }
    let (code, body) = run(&root, &["spec-sync", "--base-policy-absent"]);
    assert_eq!(
        (code, body["policy"]["source"].as_str()),
        (0, Some("base-absent"))
    );
    assert_eq!(body["policy"]["policyHash"], Value::Null);
    assert_eq!(body["policy"]["headPolicyChanged"], false);
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let (code, body) = run(&root, &["spec-sync", "--base-policy-absent"]);
    assert_eq!(code, 1);
    assert_eq!(body["policy"]["headPolicyChanged"], true);
    let (code, _) = run(&root, &["spec-sync", "--base-policy", "no-such-file.json"]);
    assert_eq!(code, 26);
}

#[test]
fn spec_sync_refuses_a_base_policy_in_the_scalar_pending_shape() {
    let (_dir, root) = workspace("review-spec-sync-scalar");
    let scalar = BASE_POLICY.replace(
        r#""pendingProposals":{"proposed":"fail","approvedUnrealized":"warn"}"#,
        r#""pendingProposals":"fail""#,
    );
    write(&root.join("base-policy.json"), &scalar);
    let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!(code, 36);
    assert_eq!(body["outcome"], "policy-invalid");
    assert_eq!(body["field"], "ci.pendingProposals");
    let version = BASE_POLICY.replace(r#""v":1"#, r#""v":2"#);
    write(&root.join("base-policy.json"), &version);
    let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (24, Some("unsupported-version"))
    );
}

#[test]
fn spec_sync_reads_the_base_policy_from_standard_input_and_pending_proposals_follow_its_levels() {
    let (_dir, root) = workspace("review-spec-sync-pending");
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let id = draft_proposal(&root, "Names keep their case.");
    let (code, _) = piped(&root, &["spec-sync", "--base-policy", "-"], BASE_POLICY);
    assert_eq!(code, 0, "an unshared draft never reaches CI");
    assert_eq!(run(&root, &["proposal", "share", &id]).0, 0);
    let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], BASE_POLICY);
    assert_eq!(code, 1, "{body}");
    assert_eq!(body["findings"][0]["code"], "pending-proposals");
    assert_eq!(body["findings"][0]["state"], "proposed");
    assert_eq!(body["findings"][0]["level"], "fail");
    let lenient = BASE_POLICY.replace(r#""proposed":"fail""#, r#""proposed":"warn""#);
    write(&root.join(".napl/policy.json"), &lenient);
    let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], &lenient);
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    assert_eq!((code, body["outcome"].as_str()), (0, Some("success")));
    assert_eq!(body["findings"][0]["level"], "warn");
    conduct(&root, "me", &mut Cursor::new("y\n"), &mut Vec::new()).unwrap();
    let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], BASE_POLICY);
    assert_eq!(code, 0);
    assert_eq!(body["findings"][0]["state"], "approvedUnrealized");
    assert_eq!(body["findings"][0]["level"], "warn");
}

#[test]
fn precommit_gates_a_policy_change_and_a_policy_deletion_by_the_policy_they_replace() {
    let (_dir, root) = workspace("review-precommit");
    let pair =
        r#"{"v":1,"review":{"minApprovals":2,"approvers":["principal:ann","principal:bo"]}}"#;
    write(&root.join(".napl/policy.json"), pair);
    let (code, body) = piped(&root, &["precommit"], "src/a.rs\nREADME.md\n");
    assert_eq!(
        (code, body["outcome"].as_str(), body["checked"].as_u64()),
        (0, Some("success"), Some(2))
    );
    let staged = "src/a.rs\n./.napl/policy.json\n";
    let refused = || {
        let (code, body) = piped(&root, &["precommit"], staged);
        assert_eq!(
            (code, body["outcome"].as_str()),
            (1, Some("policy-changed-undecided")),
            "{body}"
        );
    };
    refused();
    decide_policy(&root, "ann");
    assert_eq!(
        piped(&root, &["precommit"], staged).0,
        0,
        "the defaults ask for one approval"
    );

    write(&root.join(".napl/policy.json"), r#"{"v":1,"mode":"auto"}"#);
    assert_eq!(
        decide_policy(&root, "ann")["decisions"][0]["satisfied"],
        json!(false)
    );
    refused();
    assert_eq!(
        decide_policy(&root, "cy")["decisions"][0]["satisfied"],
        json!(false),
        "cy is no approver"
    );
    refused();
    assert_eq!(
        decide_policy(&root, "bo")["decisions"][0]["satisfied"],
        json!(true)
    );
    assert_eq!(piped(&root, &["precommit"], staged).0, 0);

    std::fs::remove_file(root.join(".napl/policy.json")).unwrap();
    refused();
    write(&root.join("base-policy.json"), pair);
    let (code, body) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
    assert_eq!(
        (code, body["findings"][0]["code"].as_str()),
        (1, Some("policy-changed-undecided"))
    );
    decide_policy(&root, "ann");
    assert_eq!(piped(&root, &["precommit"], staged).0, 0);
    assert_eq!(
        run(&root, &["spec-sync", "--base-policy", "base-policy.json"]).0,
        1,
        "the base asks for two"
    );

    write(
        &root.join(".napl/policy.json"),
        r#"{"v":1,"ci":{"pendingProposals":"fail"}}"#,
    );
    let (code, body) = piped(&root, &["precommit"], staged);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (36, Some("policy-invalid"))
    );
}

#[test]
fn the_commit_gate_names_undispositioned_prompts_unless_the_policy_turns_it_off() {
    let event = napl::event_store::links::PromptEvent {
        id: "01J0".to_string(),
        harness: "claude-code".to_string(),
        session: "s".to_string(),
        turn: None,
        parent: None,
        prompt: "text that stays local".to_string(),
        at: "2026-01-01T00:00:00Z".to_string(),
        edited_paths: Vec::new(),
    };
    let gated = parse_policy(br#"{"v":1}"#).unwrap();
    let body = undispositioned_refusal(&gated, std::slice::from_ref(&event)).unwrap();
    assert_eq!(body["outcome"], "prompts-undispositioned");
    assert_eq!(body["promptEventIds"], json!(["01J0"]));
    assert!(!body.to_string().contains("stays local"));
    assert!(undispositioned_refusal(&gated, &[]).is_none());
    let off = parse_policy(br#"{"v":1,"commitGate":"off"}"#).unwrap();
    assert!(undispositioned_refusal(&off, &[event]).is_none());
}

#[test]
fn the_git_index_is_read_in_the_prefix_compressed_and_the_padded_layout() {
    let entry = |bytes: &mut Vec<u8>, length: usize| {
        bytes.extend([0u8; 60]);
        bytes.extend(u16::try_from(length).unwrap().to_be_bytes());
    };
    let mut padded = b"DIRC\0\0\0\x02\0\0\0\x02".to_vec();
    for path in ["a/one", "a/other"] {
        let start = padded.len();
        entry(&mut padded, path.len());
        padded.extend(path.as_bytes());
        padded.resize(start + ((62 + path.len()) / 8 + 1) * 8, 0);
    }
    let mut packed = b"DIRC\0\0\0\x04\0\0\0\x02".to_vec();
    entry(&mut packed, 5);
    packed.extend(b"\0a/one\0");
    entry(&mut packed, 7);
    packed.extend(b"\x02ther\0");
    let wanted = ["a/one", "a/other"].map(str::to_string).into();
    assert_eq!(parse_index(&padded), Some(wanted));
    assert_eq!(parse_index(&packed), parse_index(&padded));
    assert_eq!(parse_index(b"DIRC\0\0\0\x09\0\0\0\0"), None);
}

#[test]
fn review_refuses_without_a_terminal_and_writes_nothing() {
    let (_dir, root) = workspace("review-no-terminal");
    draft_proposal(&root, "Names keep their case.");
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    for input in ["", "y\n", "y\ny\ny\ny\n", "yes\napprove\n"] {
        let (code, body) = piped(&root, &["review"], input);
        assert_eq!(code, 37, "{input:?}");
        assert_eq!(body["outcome"], "review-refused");
        assert_eq!(body["reason"], "no-controlling-terminal");
        assert_eq!(body["exitCode"], 37);
    }
    let status = Command::new(sut())
        .arg("review")
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(37));
    assert!(store_is_untouched(&root));
}

#[cfg(target_os = "linux")]
#[test]
fn review_refuses_at_a_pseudo_terminal_for_every_harness_marker_set() {
    let (_dir, root) = workspace("review-markers");
    draft_proposal(&root, "Names keep their case.");
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    let harnesses: [(&str, &[(&str, &str)]); 5] = [
        (
            "claude-code",
            &[("CLAUDECODE", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")],
        ),
        (
            "codex",
            &[("CODEX_SANDBOX", "seatbelt"), ("CODEX_MANAGED_BY_NPM", "1")],
        ),
        ("cursor", &[("CURSOR_AGENT", "1"), ("CURSOR_TRACE_ID", "t")]),
        (
            "copilot",
            &[("COPILOT_AGENT", "1"), ("GITHUB_COPILOT_CLI", "1")],
        ),
        ("generic", &[("NAPL_HARNESS", "generic")]),
    ];
    for (name, markers) in harnesses {
        let finished = terminal::run(&sut(), &["review"], &root, markers, "y\ny\ny\n");
        assert_eq!(finished.code, Some(37), "{name}: {}", finished.output);
        assert!(
            finished.output.contains(r#""reason":"harness-markers""#),
            "{name}: {}",
            finished.output
        );
    }
    assert!(store_is_untouched(&root));
}

#[cfg(target_os = "linux")]
#[test]
fn review_sees_a_terminal_where_a_pseudo_terminal_is_the_controlling_one() {
    let (_dir, root) = workspace("review-terminal-seen");
    let finished = terminal::run(&sut(), &["review"], &root, &[("CLAUDECODE", "1")], "");
    assert_eq!(finished.code, Some(37), "{}", finished.output);
    assert!(
        !finished.output.contains("no-controlling-terminal"),
        "{}",
        finished.output
    );
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn precommit_refuses_a_commit_whose_store_objects_are_not_staged_and_postcommit_reports_the_bypass()
{
    let (_dir, root) = workspace("review-closure");
    git(&root, &["init", "-q"]);
    let id = draft_proposal(&root, "Names keep their case.");
    assert_eq!(run(&root, &["proposal", "share", &id]).0, 0);
    git(&root, &["add", ".napl/store/proposals"]);
    let staged = git(&root, &["diff", "--cached", "--name-only"]);
    let (code, body) = piped(&root, &["precommit"], &staged);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (1, Some("store-objects-unstaged")),
        "{body}"
    );
    assert!(
        body["missing"][0]
            .as_str()
            .unwrap()
            .starts_with(".napl/store/objects/"),
        "{body}"
    );
    let (code, body) = piped(&root, &["postcommit"], &staged);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (0, Some("gate-bypassed")),
        "{body}"
    );
    assert_eq!(body["gate"], "store-objects-unstaged");
    git(&root, &["add", ".napl/store"]);
    let staged = git(&root, &["diff", "--cached", "--name-only"]);
    let (code, body) = piped(&root, &["precommit"], &staged);
    assert_eq!(
        (code, body["outcome"].as_str()),
        (0, Some("success")),
        "{body}"
    );
    assert_eq!(
        piped(&root, &["postcommit"], &staged).1["outcome"],
        "success"
    );
}

#[test]
fn the_principal_is_the_configured_id_then_the_git_identity_then_unresolved() {
    let (dir, root) = workspace("review-principal");
    let home = dir.root.join("home");
    write(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
    let spelled = |args: &[&str]| {
        let output = Command::new(sut())
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .output()
            .unwrap();
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        (
            body["principal"].as_str().unwrap_or_default().to_string(),
            body["source"].as_str().unwrap_or_default().to_string(),
        )
    };
    let owned = |id: &str, source: &str| (id.to_string(), source.to_string());
    let shown = || spelled(&["config", "principal"]);
    write(
        &home.join(".gitconfig"),
        "[user]\n\tname = Ann ; the author\n\temail = \"ann@example.org\"\n",
    );
    assert_eq!(shown(), owned("ann@example.org", "git-config"));
    let conditional = format!(
        "[includeIf \"gitdir:{}/\"]\n\tpath = work.inc\n",
        display(&dir.root.canonicalize().unwrap())
    );
    write(
        &home.join(".gitconfig"),
        &format!("[user]\n\temail = ann@example.org\n{conditional}"),
    );
    write(&home.join("work.inc"), "[user] email = ann@work.example\n");
    assert_eq!(shown(), owned("ann@work.example", "git-config"));
    write(
        &root.join(".git/config"),
        "[includeIf \"onbranch:main\"]\n\tpath = x\n",
    );
    assert_eq!(shown(), owned("unresolved", "unresolved"));
    assert_eq!(
        spelled(&["config", "principal", "ann"]),
        owned("ann", "config")
    );
    assert_eq!(shown(), owned("ann", "config"));
}

#[cfg(unix)]
#[test]
fn a_gitdir_condition_matches_what_git_matches_however_pwd_is_spelled() {
    let dir = scratch("review-principal-pwd");
    let base = dir.root.canonicalize().unwrap();
    let real = base.join("real");
    let link = base.join("link");
    let home = base.join("home");
    let top = real.join("repo");
    write(&top.join(".napl/.keep"), "");
    write(&top.join("sub/.napl/.keep"), "");
    write(
        &home.join("work.inc"),
        "[user]\n\temail = ann@work.example\n",
    );
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let run = |program: &str, args: &[&str], cwd: &Path, pwd: Option<&Path>| {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join("xdg"))
            .env("XDG_DATA_HOME", base.join("data"));
        if let Some(pwd) = pwd {
            command.env("PWD", pwd);
        }
        let output = command.output().expect("the program runs");
        assert!(output.status.success(), "{program} {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    run("git", &["init", "-q"], &top, None);
    let mut answers = std::collections::BTreeSet::new();
    for spelled in [&link, &real] {
        write(
            &home.join(".gitconfig"),
            &format!(
                "[user]\n\temail = ann@example.org\n[includeIf \"gitdir:{}/\"]\n\tpath = work.inc\n",
                display(spelled)
            ),
        );
        for below in ["repo", "repo/sub"] {
            let cwd = real.join(below);
            let linked = link.join(below);
            let linked_top = link.join("repo");
            let pwds = [
                Some(linked.as_path()),
                Some(cwd.as_path()),
                Some(home.as_path()),
                Some(linked_top.as_path()),
                None,
            ];
            for pwd in pwds {
                let git = run("git", &["config", "user.email"], &cwd, pwd);
                let shown = run(&sut(), &["config", "principal"], &cwd, pwd);
                let shown: Value = serde_json::from_str(&shown).unwrap();
                assert_eq!(
                    shown["principal"],
                    git.trim(),
                    "condition {spelled:?}, cwd {below}, PWD {pwd:?}"
                );
                answers.insert((spelled == &link, git.trim().to_string()));
            }
        }
    }
    assert_eq!(answers.len(), 3, "{answers:?}");
    write(
        &real.join("gitconfig"),
        "[user]\n\temail = ann@example.org\n[includeIf \"gitdir:./repo/\"]\n\tpath = work.inc\n",
    );
    std::fs::remove_file(home.join(".gitconfig")).unwrap();
    std::os::unix::fs::symlink(real.join("gitconfig"), home.join(".gitconfig")).unwrap();
    let git = run("git", &["config", "user.email"], &top, None);
    let shown = run(&sut(), &["config", "principal"], &top, None);
    let shown: Value = serde_json::from_str(&shown).unwrap();
    assert_eq!(git.trim(), "ann@work.example");
    assert_eq!(shown["principal"], git.trim(), "a linked global config");
}

const CODE_PATH: &str = "app/pricing.py";
const CODE: &str = "def total(items):\n    return sum(price for _, price in items)\n\n\ndef discount(amount, percent):\n    return amount - amount * percent / 100\n\n\ndef shown(amount):\n    return round(amount, 2)\n";
const PRICING_PATH: &str = "requirements/pricing.napl";
const PRICING: &str = "---\nmodule: pricing\nkind: anchored\ncovers: [\"app/**\"]\n---\n# Pricing\n\n## Totals\n\nThe total of a cart is the sum of its item prices.\n\n## Discounts\n\nA discount takes a percentage off an amount.\n";
const TOTAL: &str = "The total of a cart is the sum of its item prices.";
const DISCOUNT: &str = "A discount takes a percentage off an amount.";
const ADDED: &str = "Shown amounts keep two decimals.";
const FACTORED: &str = "return amount * (1 - percent / 100)";

fn sentence(root: &Path, text: &str) -> Value {
    napl_json(root, &["status", "--module", "pricing"])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["text"] == text)
        .unwrap()["id"]
        .clone()
}

fn anchored(label: &str) -> (Scratch, PathBuf) {
    let (dir, root) = workspace(label);
    write(&root.join(CODE_PATH), CODE);
    write(&root.join(PRICING_PATH), PRICING);
    let claim = |text: &str, lines: [u32; 2]| json!({"sentence": sentence(&root, text), "path": CODE_PATH, "lines": lines});
    let claims = dir.root.join("claims.json");
    let listed = json!([
        claim(TOTAL, [1, 2]),
        claim(DISCOUNT, [5, 6]),
        claim(DISCOUNT, [9, 10])
    ]);
    write(&claims, &listed.to_string());
    let claims = display(&claims);
    napl_json(
        &root,
        &["add", "--module", "pricing", "--attribution", &claims],
    );
    napl_json(&root, &["commit"]);
    (dir, root)
}

fn shell(root: &Path, from: &str, to: &str) {
    let path = root.join(CODE_PATH);
    let text = read(&path);
    assert!(text.contains(from), "no {from:?}");
    write(&path, &text.replace(from, to));
}

fn propose(session: &mut napl::mcp::Session, arguments: &Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "napl_propose", "arguments": arguments}});
    napl::mcp::handle_line(session, &call.to_string()).unwrap()
}

fn answer(root: &Path, arguments: &Value) -> Value {
    let mut session = napl::mcp::Session::new(Some(root.to_path_buf()));
    propose(&mut session, arguments)["result"]["structuredContent"].clone()
}

fn restating(root: &Path) -> Value {
    let event = capture_prompt(root, "tidy the discount");
    shell(root, "return amount - amount * percent / 100", FACTORED);
    json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor",
        "module": "pricing",
        "attribution": [{"sentence": sentence(root, DISCOUNT), "path": CODE_PATH, "lines": [6, 6]}]})
}

fn claims_alone(root: &Path) -> String {
    let drafted = answer(root, &restating(root));
    drafted["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{drafted}"))
        .to_string()
}

fn amendment(root: &Path, section: &str, text: &str) -> String {
    let event = capture_prompt(root, "amounts should show cents");
    let drafted = answer(
        root,
        &json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "rationale": "cents matter",
            "ops": [{"op": "add-sentence", "section": section, "text": text}]}),
    );
    drafted["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{drafted}"))
        .to_string()
}

fn number(root: &Path, id: &str) -> usize {
    1 + pending_items(root, "me")
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            Item::Proposal(found) => Some(found),
            _ => None,
        })
        .filter(|found| proposals::find(root, found).unwrap().state == "proposed")
        .position(|found| found == id)
        .unwrap()
}

fn reviewed(root: &Path, input: &str) -> (Value, String) {
    let mut screen = Vec::new();
    let body = conduct(root, "me", &mut Cursor::new(input), &mut screen).unwrap();
    (body, String::from_utf8(screen).unwrap())
}

fn state(root: &Path, id: &str) -> &'static str {
    proposals::find(root, id).unwrap().state
}

#[test]
fn a_page_numbers_each_proposal_with_its_change_and_lists_the_unexplained_lines() {
    let (_dir, root) = anchored("page-shows");
    let claims = claims_alone(&root);
    let amended = amendment(&root, "totals", ADDED);
    let event = capture_prompt(&root, "name the rounding argument");
    shell(&root, "round(amount, 2)", "round(amount, ndigits=2)");
    answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "only a keyword"}),
    );

    let (body, screen) = reviewed(&root, "");

    assert_eq!(body["decisions"], json!([]), "{body}");
    for expected in [
        "page 1/1: 2 proposals".to_string(),
        format!(
            "[{}] proposal {claims} claims code for pricing\n    why: a refactor",
            number(&root, &claims)
        ),
        format!("(claude-code): tidy the discount\n    claims only: the requirement text does not change\n    \"{DISCOUNT}\"\n      {CODE_PATH}:6-6\n        6 |     {FACTORED}\n"),
        format!(
            "[{}] proposal {amended} amends pricing\n    why: cents matter",
            number(&root, &amended)
        ),
        format!("(claude-code): amounts should show cents\n    + {ADDED}\n"),
        format!("  {CODE_PATH}:10-10\n    prompt {event}: name the rounding argument\n    answered no-spec-change: only a keyword\n"),
        "approve (a 1 2, a all), reject (r 1), open one (its number) or leave the rest (enter)?"
            .to_string(),
    ] {
        assert!(screen.contains(&expected), "{expected:?} in\n{screen}");
    }
    assert!(
        !screen.contains(&format!("{CODE_PATH}:6-6\n    prompt")),
        "{screen}"
    );
}

#[test]
fn one_answer_decides_several_and_a_number_opens_the_single_view() {
    let (_dir, root) = anchored("page-answers");
    let claims = claims_alone(&root);
    let first = amendment(&root, "totals", ADDED);
    let second = amendment(&root, "discounts", "A discount is never negative.");
    let open = format!(
        "{}\ns\na {} r {}\n{}\ne\nNo discount is negative.\ny\n",
        number(&root, &second),
        number(&root, &claims),
        number(&root, &first),
        number(&root, &second),
    );

    let (body, screen) = reviewed(&root, &open);

    let decided = body["decisions"].as_array().unwrap();
    assert_eq!(decided.len(), 3, "{body}\n{screen}");
    assert!(
        screen.contains("approve (y), reject (n), edit (e) or skip (s)?"),
        "{screen}"
    );
    assert_eq!(state(&root, &claims), "landed");
    assert_eq!(state(&root, &first), "rejected");
    assert_eq!(state(&root, &second), "landed");
    assert!(read(&root.join(PRICING_PATH)).contains("No discount is negative."));
    let approvals: Vec<&Value> = decided
        .iter()
        .filter(|one| one["outcome"] == "approved")
        .collect();
    assert_eq!(approvals.len(), 2, "{body}");
    assert_ne!(approvals[0]["subject"], approvals[1]["subject"]);
}

#[test]
fn one_answer_approves_a_page_of_at_most_ten() {
    let (_dir, root) = workspace("page-ten");
    for count in 1..=11 {
        draft_proposal(&root, &format!("Rule number {count} holds."));
    }

    let (body, screen) = reviewed(&root, "a all\na all\n");

    assert!(screen.contains("page 1/2: 10 proposals"), "{screen}");
    assert!(screen.contains("page 2/2: 1 proposal\n"), "{screen}");
    assert!(!screen.contains("[11]"), "{screen}");
    assert_eq!(body["decisions"].as_array().unwrap().len(), 11, "{body}");
    let text = read(&root.join(PROMPT));
    assert!((1..=11).all(|count| text.contains(&format!("Rule number {count} holds."))));
}

#[test]
fn conflicts_long_proposals_and_policy_keep_their_own_questions() {
    let (_dir, root) = workspace("page-alone");
    let conflicted = draft_ops(
        &root,
        json!([{"op": "modify-sentence", "sentence": greeting_sentence("It greets by name."), "text": "It greets by first name."}]),
        "first names",
    );
    write(
        &root.join(PROMPT),
        &GREETING.replace("It greets by name.", "It greets by surname."),
    );
    let long = "word ".repeat(900) + "ends here.";
    let long = draft_proposal(&root, &long);
    let short = [
        draft_proposal(&root, "Names keep their case."),
        draft_proposal(&root, "Digits are refused."),
    ];
    write(&root.join(".napl/policy.json"), BASE_POLICY);

    let (body, screen) = reviewed(&root, "a all\nn\nn\ns\n");

    assert!(screen.contains("page 1/1: 2 proposals"), "{screen}");
    assert!(
        screen.contains("2 more proposal(s) are asked about on their own"),
        "{screen}"
    );
    for id in &short {
        assert_eq!(state(&root, id), "approved-unrealized");
    }
    assert_eq!(state(&root, &long), "rejected", "{screen}");
    assert_eq!(state(&root, &conflicted), "rejected", "{screen}");
    assert_eq!(body["skipped"][0]["kind"], "policy", "{body}");
}

fn greeting_sentence(text: &str) -> String {
    napl::amend::outline(GREETING)
        .sentences
        .into_iter()
        .find(|sentence| sentence.text == text)
        .unwrap()
        .id
}

struct Meddling<F: FnOnce()> {
    screen: Vec<u8>,
    at_question: Option<F>,
}

impl<F: FnOnce()> std::io::Write for Meddling<F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.screen.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(meddle) = self.at_question.take() {
            meddle();
        }
        Ok(())
    }
}

#[test]
fn an_item_changed_since_the_page_was_printed_is_not_decided_and_is_reported() {
    let (_dir, root) = anchored("page-stale");
    let claims = claims_alone(&root);
    let amended = amendment(&root, "totals", ADDED);
    let printed_as = number(&root, &claims);
    let mut screen = Meddling {
        screen: Vec::new(),
        at_question: Some(|| shell(&root, FACTORED, "raise ValueError(percent)")),
    };

    let body = conduct(&root, "me", &mut Cursor::new("a all\n\n"), &mut screen).unwrap();

    let screen = String::from_utf8(screen.screen).unwrap();
    let report = format!(
        "{printed_as}: not decided, the proposal or its module changed since the page was printed"
    );
    assert!(screen.contains(&report), "{report:?} in\n{screen}");
    assert_eq!(state(&root, &claims), "proposed");
    assert_eq!(state(&root, &amended), "landed");
    assert_eq!(body["decisions"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(
        body["skipped"],
        json!([{"kind": "proposal", "id": claims, "reason": "changed-since-shown"}])
    );
}

#[test]
fn the_elicitation_and_the_lens_say_what_a_claims_only_proposal_claims() {
    let (_dir, root) = anchored("page-offered");
    let id = claims_alone(&root);
    let claimed = format!("6 |     {FACTORED}");

    let message = napl::review::surfaces::offer(&root, &id)
        .unwrap()
        .unwrap()
        .message;
    let lenses = napl::editor::proposal_lenses(&root, "pricing", "file:///pricing.napl");

    let arguments = &lenses[0]["command"]["arguments"][0];
    let note = arguments["note"].as_str().unwrap();
    for shown in [message.as_str(), note] {
        assert!(
            shown.contains(DISCOUNT) && shown.contains(&claimed),
            "{shown}"
        );
    }
    assert_eq!(arguments["added"], json!([]));
    shell(&root, FACTORED, "raise ValueError(percent)");
    let after = napl::editor::proposal_lenses(&root, "pricing", "file:///pricing.napl");
    assert_ne!(
        after[0]["command"]["arguments"][0]["shown"],
        arguments["shown"]
    );
}

#[test]
fn a_client_approval_after_the_claimed_code_changed_records_nothing_and_says_so() {
    let (_dir, root) = anchored("page-client-changed");
    let call = restating(&root);
    let mut session = napl::mcp::Session::new(Some(root.clone())).with_presence(clear_probe());
    napl::mcp::handle_line(
        &mut session,
        &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"capabilities": {"elicitation": {}}}}).to_string(),
    );
    let asked = propose(&mut session, &call);
    assert_eq!(asked["method"], "elicitation/create", "{asked}");
    shell(&root, FACTORED, "raise ValueError(percent)");

    let accepted = json!({"jsonrpc": "2.0", "id": asked["id"], "result": {"action": "accept", "content": {"decision": "approve"}}});
    let replied = napl::mcp::handle_line(&mut session, &accepted.to_string()).unwrap();

    let answered = &replied["result"]["structuredContent"];
    let hint = answered["policy"]["approveHint"].as_str().unwrap();
    assert!(hint.contains("changed since it was shown"), "{answered}");
    let id = answered["proposalId"].as_str().unwrap();
    assert_eq!(state(&root, id), "proposed");
}

#[test]
fn a_claim_on_a_sentence_the_module_dropped_is_marked_and_lands_nothing() {
    let (_dir, root) = anchored("page-gone");
    let id = claims_alone(&root);
    let removal = capture_prompt(&root, "drop discounts");
    let removed = answer(
        &root,
        &json!({"promptEventIds": [removal], "disposition": "amended", "module": "pricing", "rationale": "gone",
            "ops": [{"op": "modify-sentence", "sentence": sentence(&root, DISCOUNT), "text": "A voucher takes a fixed sum off."}]}),
    );
    let removed = removed["proposalId"].as_str().unwrap().to_string();
    reviewed(&root, &format!("{}\ny\n\n", number(&root, &removed)));
    assert_eq!(state(&root, &removed), "landed");

    let (body, screen) = reviewed(&root, "y\n");

    assert!(
        screen.contains("the module no longer says this, so it will claim nothing"),
        "{screen}"
    );
    assert_eq!(body["decisions"][0]["superseded"], "claims-gone", "{body}");
    assert_eq!(state(&root, &id), "superseded");
}

#[cfg(unix)]
#[test]
fn the_review_names_another_checkout_whose_drafts_wait() {
    let (dir, root) = workspace("page-elsewhere");
    let author = ["-c", "user.name=t", "-c", "user.email=t@example.org"];
    git(&root, &["init", "-q"]);
    write(&root.join(".napl/policy.json"), BASE_POLICY);
    git(&root, &["add", "-A"]);
    git(&root, &[&author[..], &["commit", "-qm", "base"]].concat());
    let linked = dir.root.join("linked");
    git(
        &root,
        &["worktree", "add", "-q", "-b", "other", &display(&linked)],
    );
    draft_proposal(&linked, "Names keep their case.");

    let (body, screen) = reviewed(&root, "");

    let linked = std::fs::canonicalize(&linked).unwrap();
    assert!(
        screen.contains(&format!(
            "1 draft(s) wait in another checkout of this repository, {}: run napl review there",
            display(&linked)
        )),
        "{screen}"
    );
    assert_eq!(body["pending"], 1, "{body}");
}

#[test]
fn a_page_says_that_a_claimed_file_is_deleted() {
    let (_dir, root) = anchored("page-deleted");
    let event = capture_prompt(&root, "drop the module");
    std::fs::remove_file(root.join(CODE_PATH)).unwrap();
    let drafted = answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "it moves elsewhere", "module": "pricing",
            "attribution": [{"sentence": sentence(&root, DISCOUNT), "path": CODE_PATH, "lines": "file"}]}),
    );
    assert!(drafted["proposalId"].is_string(), "{drafted}");

    let (_, screen) = reviewed(&root, "");

    assert!(
        screen.contains(&format!(
            "\"{DISCOUNT}\"\n    {CODE_PATH}: deleted or empty\n"
        )),
        "{screen}"
    );
}

const SHIPPING_PATH: &str = "requirements/shipping.napl";
const SHIPPING: &str = "---\nmodule: shipping\nkind: anchored\ncovers: [\"ship/**\"]\n---\n# Shipping\n\n## Rates\n\nAn order over fifty ships free.\n\n## Parcels\n\nA parcel weighs at most twenty kilos.\n";
const FREE: &str = "An order over fifty ships free.";
const WEIGHT: &str = "A parcel weighs at most twenty kilos.";
const RATES_PATH: &str = "ship/rates.py";
const RULES_PATH: &str = "app/rules.py";

fn functions(name: &str) -> String {
    (1..=20)
        .map(|at| format!("def {name}_{at}(amount):\n    return amount * {at}\n\n\n"))
        .collect()
}

fn sentence_of(root: &Path, module: &str, text: &str) -> Value {
    napl_json(root, &["status", "--module", module])["plan"]["sentences"]
        .as_array()
        .unwrap()
        .iter()
        .find(|sentence| sentence["text"] == text)
        .unwrap()["id"]
        .clone()
}

fn shop(label: &str) -> (Scratch, PathBuf) {
    let (dir, root) = anchored(label);
    write(&root.join(RULES_PATH), &functions("rule"));
    write(&root.join(RATES_PATH), &functions("rate"));
    write(&root.join(SHIPPING_PATH), SHIPPING);
    let whole = |module: &str, text: &str, path: &str, lines: [u32; 2]| json!({"sentence": sentence_of(&root, module, text), "path": path, "lines": lines});
    let listed = [
        (
            "pricing",
            json!([
                whole("pricing", TOTAL, CODE_PATH, [1, 2]),
                whole("pricing", TOTAL, RULES_PATH, [1, 80])
            ]),
        ),
        (
            "shipping",
            json!([whole("shipping", FREE, RATES_PATH, [1, 80])]),
        ),
    ];
    for (module, claims) in listed {
        let file = dir.root.join(format!("{module}-claims.json"));
        write(&file, &claims.to_string());
        napl_json(
            &root,
            &["add", "--module", module, "--attribution", &display(&file)],
        );
        napl_json(&root, &["commit"]);
    }
    (dir, root)
}

struct Restated {
    id: String,
    event: String,
}

fn restated(root: &Path, module: &str, prompt: &str, claims: Value) -> Restated {
    let event = capture_prompt(root, prompt);
    let drafted = answer(
        root,
        &json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor", "module": module, "attribution": claims}),
    );
    Restated {
        id: drafted["proposalId"]
            .as_str()
            .unwrap_or_else(|| panic!("{drafted}"))
            .to_string(),
        event,
    }
}

fn claim(root: &Path, module: &str, text: &str, path: &str, lines: [u32; 2]) -> Value {
    json!({"sentence": sentence_of(root, module, text), "path": path, "lines": lines})
}

fn rewritten(root: &Path, path: &str, from: &str, to: &str) {
    let file = root.join(path);
    let text = read(&file);
    assert!(text.contains(from), "no {from:?}");
    write(&file, &text.replacen(from, to, 1));
}

fn refactored(
    root: &Path,
    module: &str,
    path: &str,
    text: &str,
    at: u32,
    prompt: &str,
) -> Restated {
    rewritten(
        root,
        path,
        &format!("return amount * {at}\n"),
        &format!("return {at} * amount\n"),
    );
    let line = 4 * at - 2;
    let claims = json!([claim(root, module, text, path, [line, line])]);
    restated(root, module, prompt, claims)
}

fn amended(root: &Path, module: &str, section: &str, text: &str) -> String {
    let event = capture_prompt(root, "say what it does now");
    let drafted = answer(
        root,
        &json!({"promptEventIds": [event], "disposition": "amended", "module": module, "rationale": "new behaviour",
            "ops": [{"op": "add-sentence", "section": section, "text": text}]}),
    );
    drafted["proposalId"]
        .as_str()
        .unwrap_or_else(|| panic!("{drafted}"))
        .to_string()
}

fn entry_at(screen: &str, title: &str) -> usize {
    screen
        .lines()
        .find(|line| line.starts_with('[') && line.contains(title))
        .unwrap_or_else(|| panic!("no entry {title:?} in\n{screen}"))[1..]
        .split(']')
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn entries(screen: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut open: Option<String> = None;
    for line in screen.lines() {
        if line.starts_with('[') {
            found.extend(open.take());
            open = Some(format!("{line}\n"));
        } else if line.starts_with("    ") && open.is_some() {
            open.iter_mut().for_each(|entry| {
                entry.push_str(line);
                entry.push('\n');
            });
        } else {
            found.extend(open.take());
        }
    }
    found.extend(open);
    found
}

#[test]
fn claims_only_proposals_of_a_module_are_one_entry_that_says_each_sentence_and_range_once() {
    let (_dir, root) = shop("group-entry");
    shell(&root, "return amount - amount * percent / 100", FACTORED);
    let discount = || claim(&root, "pricing", DISCOUNT, CODE_PATH, [6, 6]);
    let first = restated(&root, "pricing", "tidy the discount", json!([discount()]));
    let second = restated(&root, "pricing", "name it better", json!([discount()]));
    shell(
        &root,
        "sum(price for _, price in items)",
        "sum(cost for _, cost in items)",
    );
    let total = json!([claim(&root, "pricing", TOTAL, CODE_PATH, [1, 2])]);
    let third = restated(&root, "pricing", "rename price to cost", total);
    let lone = refactored(&root, "shipping", RATES_PATH, WEIGHT, 2, "tidy the rates");
    amendment(&root, "totals", ADDED);

    let (body, screen) = reviewed(&root, "");

    assert_eq!(body["decisions"], json!([]), "{body}");
    assert_eq!(body["pending"], 5, "{body}");
    assert!(screen.contains("page 1/1: 5 proposals"), "{screen}");
    let listed = entries(&screen);
    assert_eq!(listed.len(), 3, "{screen}");
    let group = listed
        .iter()
        .find(|entry| {
            entry.contains(
                "] 3 proposals claim code for pricing: the requirement text does not change\n",
            )
        })
        .unwrap_or_else(|| panic!("{screen}"));
    for expected in [
        format!("    \"{DISCOUNT}\"\n      {CODE_PATH}:6-6\n        6 |     {FACTORED}\n"),
        format!("    \"{TOTAL}\"\n      {CODE_PATH}:1-2\n        1 | def total(items):\n        2 |     return sum(cost for _, cost in items)\n"),
        format!("    proposal {}\n      why: a refactor\n      prompt {} (claude-code): tidy the discount\n", first.id, first.event),
        format!("    proposal {}\n      why: a refactor\n      prompt {} (claude-code): name it better\n", second.id, second.event),
        format!("    proposal {}\n      why: a refactor\n      prompt {} (claude-code): rename price to cost\n", third.id, third.event),
    ] {
        assert!(group.contains(&expected), "{expected:?} in\n{screen}");
    }
    assert_eq!(group.matches(DISCOUNT).count(), 1, "{group}");
    assert_eq!(group.matches(":6-6").count(), 1, "{group}");
    assert_eq!(group.matches(TOTAL).count(), 1, "{group}");
    assert!(
        listed.iter().any(|entry| entry.starts_with('[')
            && entry.contains(&format!(
                "] proposal {} claims code for shipping\n",
                lone.id
            ))
            && entry.contains("claims only: the requirement text does not change\n")),
        "{screen}"
    );
    assert!(!screen.contains("claim code for shipping"), "{screen}");
}

#[test]
fn a_grouped_entry_shows_what_a_single_view_would_and_is_split_instead_of_cut() {
    let (_dir, root) = shop("group-split");
    let gone = refactored(
        &root,
        "pricing",
        RULES_PATH,
        DISCOUNT,
        15,
        "say discounts in vouchers",
    );
    let event = capture_prompt(&root, "drop discounts");
    let removed = answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "amended", "module": "pricing", "rationale": "gone",
            "ops": [{"op": "modify-sentence", "sentence": sentence(&root, DISCOUNT), "text": "A voucher takes a fixed sum off."}]}),
    );
    let removed = removed["proposalId"].as_str().unwrap().to_string();
    reviewed(&root, &format!("{}\ny\n\n", number(&root, &removed)));
    assert_eq!(state(&root, &removed), "landed");

    let mut members = vec![gone.id];
    let lost = refactored(&root, "pricing", RULES_PATH, TOTAL, 1, "tidy rule one");
    rewritten(&root, RULES_PATH, "return 1 * amount\n", "return 0\n");
    members.push(lost.id);
    let event = capture_prompt(&root, "drop the module");
    std::fs::remove_file(root.join(CODE_PATH)).unwrap();
    let deleted = answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "it moved", "module": "pricing",
            "attribution": [{"sentence": sentence(&root, TOTAL), "path": CODE_PATH, "lines": "file"}]}),
    );
    members.push(deleted["proposalId"].as_str().unwrap().to_string());
    let long = "please tidy this rule and keep what it does ".repeat(12);
    for at in 2..=14 {
        members.push(refactored(&root, "pricing", RULES_PATH, TOTAL, at, &long).id);
    }

    let (_, screen) = reviewed(&root, "");

    assert!(screen.contains("page 1/1: 16 proposals"), "{screen}");
    let listed = entries(&screen);
    assert!(listed.len() > 1 && listed.len() < 10, "{screen}");
    for entry in &listed {
        let (_, after_number) = entry.split_once("] ").unwrap();
        assert!(after_number.chars().count() <= 4000, "{entry}");
        assert!(
            after_number.contains("proposals claim code for pricing"),
            "{entry}"
        );
    }
    for id in &members {
        let said = listed
            .iter()
            .map(|entry| entry.matches(&format!("proposal {id}\n")).count())
            .sum::<usize>();
        assert_eq!(said, 1, "{id} in\n{screen}");
    }
    for expected in [
        "the module no longer says this, so it will claim nothing\n".to_string(),
        format!("      {CODE_PATH}: deleted or empty\n"),
        "      1 claimed range(s) changed or repeat since and will not be claimed\n".to_string(),
        "      app/rules.py:58-58\n        58 |     return 15 * amount\n".to_string(),
    ] {
        assert!(screen.contains(&expected), "{expected:?} in\n{screen}");
    }
    assert!(!screen.contains("asked about on their own"), "{screen}");
}

#[cfg(unix)]
#[test]
fn claimed_lines_that_cannot_be_read_never_join_a_group() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_dir, root) = shop("group-unreadable");
    let pricing = [2, 3].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy"));
    let shipping = [2, 3].map(|at| refactored(&root, "shipping", RATES_PATH, WEIGHT, at, "tidy"));
    let rates = root.join(RATES_PATH);
    std::fs::set_permissions(&rates, std::fs::Permissions::from_mode(0o000)).unwrap();

    let (_, screen) = reviewed(&root, "");

    std::fs::set_permissions(&rates, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(screen.contains("page 1/1: 2 proposals"), "{screen}");
    assert!(
        screen.contains("2 proposals claim code for pricing"),
        "{screen}"
    );
    assert!(!screen.contains("claim code for shipping"), "{screen}");
    assert!(
        screen.contains("2 more proposal(s) are asked about on their own"),
        "{screen}"
    );
    for one in &shipping {
        assert!(
            screen.contains(&format!("proposal {} claims code for shipping\n", one.id)),
            "{screen}"
        );
    }
    assert!(
        screen.contains("claimed lines could not be read"),
        "{screen}"
    );
    for one in &pricing {
        assert!(
            screen.contains(&format!("    proposal {}\n", one.id)),
            "{screen}"
        );
    }
}

#[test]
fn one_answer_decides_every_member_and_reports_the_one_that_changed() {
    let (_dir, root) = shop("group-answer");
    shell(&root, "return amount - amount * percent / 100", FACTORED);
    let discount = || claim(&root, "pricing", DISCOUNT, CODE_PATH, [6, 6]);
    let first = restated(&root, "pricing", "tidy the discount", json!([discount()]));
    let second = restated(&root, "pricing", "name it better", json!([discount()]));
    let third = refactored(&root, "pricing", RULES_PATH, TOTAL, 2, "tidy rule two");
    let fourth = refactored(&root, "shipping", RATES_PATH, WEIGHT, 3, "tidy rate three");
    let (_, screen) = reviewed(&root, "");
    let group = entry_at(&screen, "3 proposals claim code for pricing");
    let other = entry_at(&screen, &fourth.id);
    let mut meddling = Meddling {
        screen: Vec::new(),
        at_question: Some(|| rewritten(&root, RULES_PATH, "return 2 * amount\n", "return 0\n")),
    };

    let input = format!("a {group} r {other}\n\n");
    let body = conduct(&root, "me", &mut Cursor::new(input), &mut meddling).unwrap();

    let screen = String::from_utf8(meddling.screen).unwrap();
    assert_eq!(state(&root, &first.id), "landed", "{screen}");
    assert_eq!(state(&root, &second.id), "landed", "{screen}");
    assert_eq!(state(&root, &third.id), "proposed", "{screen}");
    assert_eq!(state(&root, &fourth.id), "rejected", "{screen}");
    let decided = body["decisions"].as_array().unwrap();
    assert_eq!(decided.len(), 3, "{body}");
    let distinct = |member: &str| {
        decided
            .iter()
            .map(|one| one[member].to_string())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    assert_eq!((distinct("subject"), distinct("id")), (3, 3), "{body}");
    assert_eq!(
        body["skipped"],
        json!([{"kind": "proposal", "id": third.id, "reason": "changed-since-shown"}])
    );
    for expected in [
        format!("{group}: {} not decided, the proposal or its module changed since the page was printed", third.id),
        format!("{group}: approved and landed (2 proposals)\n"),
        format!("{other}: rejected\n"),
    ] {
        assert!(screen.contains(&expected), "{expected:?} in\n{screen}");
    }
}

#[test]
fn a_rejected_group_rejects_every_member_with_a_decision_each() {
    let (_dir, root) = shop("group-rejected");
    let ids = [2, 3, 4].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy").id);

    let (body, screen) = reviewed(&root, "r 1\n");

    assert!(screen.contains("1: rejected (3 proposals)\n"), "{screen}");
    assert!(
        ids.iter().all(|id| state(&root, id) == "rejected"),
        "{screen}"
    );
    assert_eq!(body["decisions"].as_array().unwrap().len(), 3, "{body}");
    assert_eq!(body["skipped"], json!([]), "{body}");
}

#[test]
fn the_number_of_a_grouped_entry_opens_its_members_one_at_a_time() {
    let (_dir, root) = shop("group-opened");
    let mut ids =
        [2, 3, 4].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy").id);
    ids.sort();

    let (body, screen) = reviewed(&root, "1\ny\nn\ns\na 1\n");

    for id in &ids {
        assert!(
            screen.contains(&format!("1/1 proposal {id} claims code for pricing\n")),
            "{screen}"
        );
    }
    assert_eq!(
        screen
            .matches("approve (y), reject (n) or skip (s)?")
            .count(),
        3,
        "{screen}"
    );
    assert_eq!(
        screen.matches("approve (a 1 2, a all)").count(),
        2,
        "{screen}"
    );
    assert_eq!(
        ids.each_ref().map(|id| state(&root, id)),
        ["landed", "rejected", "landed"],
        "{screen}"
    );
    assert_eq!(body["decisions"].as_array().unwrap().len(), 3, "{body}");
    assert_eq!(body["skipped"], json!([]), "{body}");
}

#[test]
fn the_end_of_input_inside_a_grouped_entry_leaves_the_rest_waiting() {
    let (_dir, root) = shop("group-ended");
    let ids = [2, 3].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy").id);

    let (body, screen) = reviewed(&root, "1\n");

    assert_eq!(
        screen
            .matches("approve (y), reject (n) or skip (s)?")
            .count(),
        1,
        "{screen}"
    );
    assert!(
        ids.iter().all(|id| state(&root, id) == "proposed"),
        "{screen}"
    );
    assert_eq!(body["skipped"].as_array().unwrap().len(), 2, "{body}");
}

struct Ending(std::collections::VecDeque<&'static str>);

impl std::io::Read for Ending {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        let line = self.0.pop_front().unwrap_or_default().as_bytes();
        into[..line.len()].copy_from_slice(line);
        Ok(line.len())
    }
}

#[test]
fn an_earlier_end_of_input_does_not_cut_a_later_opening_short() {
    let (_dir, root) = shop("group-reopened");
    let ids = [2, 3].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy").id);
    let typed = Ending(["1\n", "", "1\n", "y\n", "y\n"].into());

    let mut screen = Vec::new();
    conduct(
        &root,
        "me",
        &mut std::io::BufReader::new(typed),
        &mut screen,
    )
    .unwrap();

    let screen = String::from_utf8(screen).unwrap();
    assert!(
        ids.iter().all(|id| state(&root, id) == "landed"),
        "{screen}"
    );
}

#[test]
fn only_claims_only_proposals_that_wait_are_grouped_and_nothing_lands_unanswered() {
    let (_dir, root) = shop("group-unchanged");
    let claims = [2, 3].map(|at| refactored(&root, "pricing", RULES_PATH, TOTAL, at, "tidy").id);
    let added = amendment(&root, "totals", ADDED);
    let event = capture_prompt(&root, "raise the free threshold");
    let conflicted = answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "amended", "module": "shipping", "rationale": "wording",
            "ops": [{"op": "modify-sentence", "sentence": sentence_of(&root, "shipping", FREE), "text": "An order over sixty ships free."}]}),
    );
    let conflicted = conflicted["proposalId"].as_str().unwrap().to_string();
    write(
        &root.join(SHIPPING_PATH),
        &SHIPPING.replace("over fifty", "over seventy"),
    );
    write(&root.join(".napl/policy.json"), BASE_POLICY);

    let (body, screen) = reviewed(&root, "");

    assert_eq!(body["pending"], 5, "{body}");
    assert_eq!(body["decisions"], json!([]), "{body}");
    assert_eq!(body["skipped"].as_array().unwrap().len(), 5, "{body}");
    assert!(screen.contains("page 1/1: 3 proposals"), "{screen}");
    let listed = entries(&screen);
    let group = listed
        .iter()
        .find(|entry| entry.contains("] 2 proposals claim code for pricing"))
        .unwrap_or_else(|| panic!("{screen}"));
    assert_eq!(listed.len(), 2, "{screen}");
    assert!(
        !group.contains(&added) && !group.contains(&conflicted),
        "{group}"
    );
    assert!(
        claims
            .iter()
            .chain([&added])
            .all(|id| state(&root, id) == "proposed"),
        "{screen}"
    );
    assert_eq!(state(&root, &conflicted), "conflict", "{screen}");

    let (body, screen) = reviewed(&root, "a all\ny\n");

    assert!(
        screen.contains(&format!("proposal {conflicted} amends shipping\n")),
        "{screen}"
    );
    assert!(screen.contains("policy"), "{screen}");
    assert_eq!(state(&root, &conflicted), "conflict", "{screen}");
    assert_eq!(
        body["decisions"].as_array().unwrap().len(),
        3,
        "{body}\n{screen}"
    );
    assert!(
        claims
            .iter()
            .chain([&added])
            .all(|id| state(&root, id) == "landed"),
        "{screen}"
    );
}

#[test]
fn a_session_of_seventeen_claims_and_five_amendments_takes_one_answer() {
    let (_dir, root) = shop("group-session");
    let mut claims = Vec::new();
    for at in 1..=9 {
        let text = if at % 2 == 0 { TOTAL } else { DISCOUNT };
        let prompt = format!("tidy rule {at} without changing what it does");
        claims.push(refactored(&root, "pricing", RULES_PATH, text, at, &prompt).id);
    }
    for at in 2..=9 {
        let text = if at % 2 == 0 { FREE } else { WEIGHT };
        let prompt = format!("simplify rate {at}, keep behaviour");
        claims.push(refactored(&root, "shipping", RATES_PATH, text, at, &prompt).id);
    }
    let amendments = [
        ("pricing", "totals", ADDED),
        ("pricing", "discounts", "A discount is never negative."),
        ("pricing", "totals", "An empty cart totals zero."),
        ("shipping", "rates", "Shipping is free on birthdays."),
        ("shipping", "parcels", "A parcel has a label."),
    ]
    .map(|(module, section, text)| amended(&root, module, section, text));

    let (body, screen) = reviewed(&root, "a all\n");

    assert_eq!(claims.len(), 17);
    assert_eq!(
        screen.matches("approve (a 1 2, a all)").count(),
        1,
        "{screen}"
    );
    assert!(screen.contains("page 1/1: 22 proposals"), "{screen}");
    let listed = entries(&screen);
    let grouped = listed
        .iter()
        .filter(|entry| entry.contains("proposals claim code for"))
        .count();
    assert_eq!((listed.len(), grouped), (7, 2), "{screen}");
    assert_eq!(body["decisions"].as_array().unwrap().len(), 22, "{body}");
    assert!(
        claims
            .iter()
            .chain(&amendments)
            .all(|id| state(&root, id) == "landed"),
        "{screen}"
    );
}

#[test]
fn a_claim_that_names_two_standing_sentences_is_not_said_to_have_lost_them() {
    let (_dir, root) = anchored("page-two-sentences");
    let text = read(&root.join(PRICING_PATH));
    let line = |wanted: &str| 1 + text.lines().position(|one| one.contains(wanted)).unwrap();
    let (first, last) = (line(TOTAL), line(DISCOUNT));
    let event = capture_prompt(&root, "tidy the discount");
    shell(&root, "return amount - amount * percent / 100", FACTORED);
    let drafted = answer(
        &root,
        &json!({"promptEventIds": [event], "disposition": "no-spec-change", "reason": "a refactor", "module": "pricing",
            "attribution": [{"sentence": {"promptLines": [first, last]}, "path": CODE_PATH, "lines": [6, 6]}]}),
    );
    assert!(drafted["proposalId"].is_string(), "{drafted}");

    let (_, screen) = reviewed(&root, "");

    assert!(
        screen.contains(TOTAL) && screen.contains(DISCOUNT),
        "{screen}"
    );
    assert!(!screen.contains("no longer says this"), "{screen}");
}
