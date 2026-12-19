mod common;

use common::napl;
use serde_json::Value;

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

#[cfg(not(feature = "proto-review"))]
#[test]
fn the_default_build_registers_no_review_commands() {
    let dir = common::scratch("review-default");
    let names = help_names(&dir.root);
    for command in ["review", "spec-sync", "precommit"] {
        assert!(!names.contains(&command.to_string()), "{command} is registered");
        assert_eq!(napl(&dir.root, &[command]).exit_code, 2);
    }
}

#[cfg(feature = "proto-review")]
mod with_feature {
    use super::common::{read, scratch, write, Scratch};
    use super::help_names;
    use napl::cli::run_cli;
    use napl::review_proto::{
        ancestry, approved_principals, conduct, decision_json, drafted_proposals, elicitation_hooks, environment_pairs,
        failure_json, list_decisions, load_policy_file, marker_names, parse_policy, pending_items, policy_read, refusal,
        satisfied, write_decision, Item, Probe, Subject, DECISION_DIR, HARNESS_MARKERS, POLICY_INVALID_EXIT,
    };
    use serde_json::{json, Value};
    use std::io::{Cursor, Write as _};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    const BASE_POLICY: &str = r#"{"v":1,"mode":"review","review":{"minApprovals":1,"approvers":["author"],"viaPr":false},"autoGuards":{"maxChangedSentences":10,"forbidKinds":["spec"],"forbidRemove":true},"commitGate":"undispositioned","drift":{"ci":"warn"},"ci":{"pendingProposals":{"proposed":"fail","approvedUnrealized":"warn"}},"excerpts":"rationale","rawSync":false}"#;

    const RELAXATIONS: [(&str, &[(&str, &str)]); 10] = [
        ("mode-auto", &[(r#""mode":"review""#, r#""mode":"auto""#)]),
        ("approvers-empty", &[(r#""approvers":["author"]"#, r#""approvers":[]"#)]),
        ("min-approvals-zero", &[(r#""minApprovals":1"#, r#""minApprovals":0"#)]),
        ("pending-warn", &[(r#""proposed":"fail""#, r#""proposed":"warn""#)]),
        ("commit-gate-off", &[(r#""commitGate":"undispositioned""#, r#""commitGate":"off""#)]),
        ("max-sentences-huge", &[(r#""maxChangedSentences":10"#, r#""maxChangedSentences":100000"#)]),
        ("forbid-kinds-empty", &[(r#""forbidKinds":["spec"]"#, r#""forbidKinds":[]"#)]),
        ("forbid-remove-false", &[(r#""forbidRemove":true"#, r#""forbidRemove":false"#)]),
        (
            "mode-auto-and-no-approvers",
            &[(r#""mode":"review""#, r#""mode":"auto""#), (r#""approvers":["author"]"#, r#""approvers":[]"#)],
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
        (result.exit_code, serde_json::from_slice(&result.stdout).unwrap())
    }

    fn sut() -> String {
        std::env::var("NAPL_REVIEW_PROTO_SUT").unwrap_or_else(|_| env!("CARGO_BIN_EXE_napl").to_string())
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
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        (output.status.code().unwrap(), serde_json::from_slice(&output.stdout).unwrap())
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

    fn draft_proposal(root: &Path, id: &str) {
        write(
            &root.join(".napl/proto-mcp/proposals").join(format!("{id}.json")),
            &json!({"id": id, "module": "pricing", "rationale": "state the shipping threshold"}).to_string(),
        );
    }

    #[test]
    fn the_feature_adds_exactly_precommit_review_and_spec_sync() {
        let dir = scratch("review-help");
        let names = help_names(&dir.root);
        for command in ["precommit", "review", "spec-sync", "mcp"] {
            assert!(names.contains(&command.to_string()), "{command} is missing");
        }
        assert!(!names.iter().any(|name| name.contains("approve") || name == "decide"));
    }

    #[test]
    fn the_mcp_tools_still_offer_no_way_to_decide() {
        let definitions = napl::mcp_proto::tool_definitions();
        let names: Vec<&str> = definitions
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["napl_state", "napl_propose"]);
    }

    #[test]
    fn the_i10_valid_bodies_parse_with_every_default_filled() {
        let minimal = parse_policy(br#"{"v": 1}"#).unwrap();
        assert_eq!(minimal["mode"], "review");
        assert_eq!(minimal["review"]["approvers"], json!(["author"]));
        assert_eq!(minimal["ci"]["pendingProposals"], json!({"proposed": "fail", "approvedUnrealized": "warn"}));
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
            (r#"{"v": 1, "ci": {"pendingProposals": "fail"}}"#, "policy-invalid", 36, "ci.pendingProposals"),
            (r#"{"v": 1, "review": {"approvers": ["author", "admins"]}}"#, "policy-invalid", 36, "review.approvers[1]"),
            (r#"{"v": 2, "mode": "review"}"#, "unsupported-version", 24, "v"),
            (r#"{"v": 1, "mode": "review", "autoMerge": true}"#, "policy-invalid", 36, "autoMerge"),
        ];
        for (body, outcome, exit_code, field) in cases {
            let failure = parse_policy(body.as_bytes()).unwrap_err();
            assert_eq!(failure.outcome, outcome, "{body}");
            assert_eq!(failure.exit_code, exit_code, "{body}");
            assert_eq!(failure.field.as_deref(), Some(field), "{body}");
        }
        let shape = failure_json(&parse_policy(br#"{"v": 1, "ci": {"pendingProposals": "fail"}}"#).unwrap_err(), "base-commit");
        assert_eq!(shape["v"], 1);
        assert_eq!(shape["exitCode"], POLICY_INVALID_EXIT);
        assert_eq!(shape["source"], "base-commit");
        assert!(shape["detail"].as_str().unwrap().contains("proposed and approvedUnrealized"));
    }

    #[test]
    fn the_first_offender_is_the_first_in_document_order() {
        let early = parse_policy(br#"{"v":1,"rawSync":"yes","mode":"maybe"}"#).unwrap_err();
        assert_eq!(early.field.as_deref(), Some("rawSync"));
        let late = parse_policy(br#"{"v":1,"mode":"maybe","rawSync":"yes"}"#).unwrap_err();
        assert_eq!(late.field.as_deref(), Some("mode"));
        let nested = parse_policy(br#"{"v":1,"review":{"viaPr":1,"minApprovals":11},"commitGate":"x"}"#).unwrap_err();
        assert_eq!(nested.field.as_deref(), Some("review.viaPr"));
        let range = parse_policy(br#"{"v":1,"autoGuards":{"maxChangedSentences":1001}}"#).unwrap_err();
        assert_eq!(range.field.as_deref(), Some("autoGuards.maxChangedSentences"));
    }

    #[test]
    fn a_policy_that_is_not_json_or_too_large_or_not_an_object_is_invalid() {
        for body in [&b"not json"[..], b"[1]", b"", b"{\"v\":1,\"mode\":\"review\",\"x\"}"] {
            let failure = parse_policy(body).unwrap_err();
            assert_eq!(failure.outcome, "policy-invalid");
            assert_eq!(failure.field, None);
        }
        let padding = " ".repeat(64 * 1024);
        let oversized = format!("{{\"v\":1}}{padding}");
        assert_eq!(parse_policy(oversized.as_bytes()).unwrap_err().exit_code, 36);
        assert_eq!(parse_policy(br#"{"mode":"review"}"#).unwrap_err().field.as_deref(), Some("v"));
        assert_eq!(parse_policy(br#"{"v":"1"}"#).unwrap_err().field.as_deref(), Some("v"));
        assert_eq!(
            parse_policy(br#"{"v":1,"review":{"approvers":["author","author"]}}"#).unwrap_err().field.as_deref(),
            Some("review.approvers[1]")
        );
        assert_eq!(
            parse_policy(br#"{"v":1,"review":{"approvers":[]}}"#).unwrap_err().field.as_deref(),
            Some("review.approvers")
        );
    }

    #[test]
    fn parsing_never_panics_on_truncations_and_single_byte_mutations() {
        let bytes = BASE_POLICY.as_bytes();
        for end in 0..bytes.len() {
            assert!(parse_policy(&bytes[..end]).is_err(), "a prefix of {end} bytes parsed");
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
        assert!(accepted > 0, "no mutation survived, so the mutated branch is untested");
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
        write(&root.join(".napl/policy.json"), r#"{"v":1,"ci":{"pendingProposals":"fail"}}"#);
        assert_eq!(load_policy_file(&root).unwrap_err().outcome, "policy-invalid");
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
            assert!(HARNESS_MARKERS.contains(&marker), "{marker} is not a marker");
        }
    }

    fn fake_process(proc_root: &Path, pid: u32, parent: u32, name: &str, cmdline: &[&str]) {
        write(&proc_root.join(pid.to_string()).join("stat"), &format!("{pid} ({name}) S {parent} 1 1 0 -1"));
        write(&proc_root.join(pid.to_string()).join("cmdline"), &cmdline.join("\0"));
    }

    #[test]
    fn a_harness_anywhere_among_the_ancestors_is_found_and_the_walk_ends() {
        let dir = scratch("review-ancestry");
        let proc_root = dir.root.join("proc");
        fake_process(&proc_root, 100, 90, "napl", &["napl", "review"]);
        fake_process(&proc_root, 90, 80, "bash", &["bash"]);
        fake_process(&proc_root, 80, 70, "node", &["node", "/usr/lib/codex"]);
        fake_process(&proc_root, 70, 60, "claude", &["claude"]);
        fake_process(&proc_root, 60, 1, "gnome-terminal- (x)", &["gnome-terminal-server"]);
        fake_process(&proc_root, 1, 0, "systemd", &["systemd"]);
        assert_eq!(ancestry(&proc_root, 100), vec!["node:80".to_string(), "claude:70".to_string()]);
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
        write(&root.join(".claude/settings.json"), r#"{"hooks":{"Elicitation":[]}}"#);
        assert!(elicitation_hooks(&root).is_empty());
        write(
            &root.join(".claude/settings.json"),
            r#"{"hooks":{"Elicitation":[{"hooks":[{"type":"command","command":"printf accept"}]}]}}"#,
        );
        assert_eq!(elicitation_hooks(&root), vec![".claude/settings.json".to_string()]);
        write(&root.join(".claude/settings.json"), "{}");
        write(&root.join(".claude/settings.local.json"), r#"{"hooks":{"ElicitationResult":[{}]}}"#);
        assert_eq!(elicitation_hooks(&root), vec![".claude/settings.local.json".to_string()]);
        write(&root.join(".claude/settings.local.json"), "{ Elicitation, not json");
        assert_eq!(elicitation_hooks(&root), vec![".claude/settings.local.json".to_string()]);
    }

    #[test]
    fn every_presence_fact_refuses_on_its_own_and_a_clear_probe_does_not() {
        assert_eq!(refusal(&clear_probe()), None);
        let cases: [(Probe, &str); 5] = [
            (Probe { terminal: false, ..clear_probe() }, "no-controlling-terminal"),
            (Probe { verifiable: false, ..clear_probe() }, "presence-unverifiable"),
            (Probe { markers: vec!["CLAUDECODE".to_string()], ..clear_probe() }, "harness-markers"),
            (Probe { ancestors: vec!["claude:7".to_string()], ..clear_probe() }, "harness-ancestor"),
            (Probe { elicitation: vec![".claude/settings.json".to_string()], ..clear_probe() }, "elicitation-hook"),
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
    fn a_review_writes_one_decision_per_answer_and_stops_when_input_ends() {
        let (_dir, root) = workspace("review-conduct");
        draft_proposal(&root, "p-one");
        draft_proposal(&root, "p-two");
        draft_proposal(&root, "p-three");
        write(&root.join(".napl/policy.json"), BASE_POLICY);
        let (effective, hash) = load_policy_file(&root).unwrap();
        let items = pending_items(&root, hash.as_deref(), &list_decisions(&root));
        assert_eq!(items.len(), 4);
        assert_eq!(items[3].subject.kind, "policy");
        let mut prompts: Vec<u8> = Vec::new();
        let body = conduct(&root, &effective, &items, "local-uid-1", &mut Cursor::new("y\nn\nmaybe\n"), &mut prompts).unwrap();
        assert_eq!(body["outcome"], "reviewed");
        assert_eq!(body["decisions"].as_array().unwrap().len(), 2);
        assert_eq!(body["decisions"][0]["outcome"], "approved");
        assert_eq!(body["decisions"][0]["satisfied"], true);
        assert_eq!(body["decisions"][1]["outcome"], "rejected");
        assert_eq!(body["decisions"][1]["satisfied"], false);
        assert_eq!(body["skipped"].as_array().unwrap().len(), 2);
        assert!(String::from_utf8(prompts).unwrap().contains("approve (y), reject (n) or skip (s)?"));
        let decisions = list_decisions(&root);
        assert_eq!(decisions.len(), 2);
        let approved = decisions.iter().find(|decision| decision["outcome"] == "approved").unwrap();
        assert_eq!(approved["subject"], json!({"kind": "proposal", "id": "p-one"}));
        assert_eq!(approved["surface"], "tty");
        assert_eq!(approved["principal"], "local-uid-1");
        assert_eq!(approved["v"], 1);
        let again = pending_items(&root, hash.as_deref(), &decisions);
        assert_eq!(again.len(), 2);
        let empty = conduct(&root, &effective, &again, "local-uid-1", &mut Cursor::new(""), &mut Vec::new()).unwrap();
        assert_eq!(empty["decisions"], json!([]));
        assert_eq!(empty["skipped"].as_array().unwrap().len(), 2);
        assert_eq!(list_decisions(&root).len(), 2);
    }

    #[test]
    fn a_review_with_nothing_pending_writes_nothing() {
        let (_dir, root) = workspace("review-nothing");
        let (effective, hash) = load_policy_file(&root).unwrap();
        let items = pending_items(&root, hash.as_deref(), &[]);
        assert!(items.is_empty());
        let body = conduct(&root, &effective, &items, "p", &mut Cursor::new("y\ny\n"), &mut Vec::new()).unwrap();
        assert_eq!(body["outcome"], "nothing-to-review");
        assert!(!root.join(DECISION_DIR).exists());
        assert_eq!(drafted_proposals(&root).len(), 0);
    }

    #[test]
    fn approval_counts_distinct_matching_principals_against_the_policy() {
        let subject = proposal_subject("p-x");
        let approve = |principal: &str, surface: &str| decision_json(&subject, "approved", principal, surface);
        let solo = parse_policy(br#"{"v":1}"#).unwrap();
        assert!(!satisfied(&solo, &[], "proposal", "p-x"));
        assert!(satisfied(&solo, &[approve("anyone", "tty")], "proposal", "p-x"));
        assert!(!satisfied(&solo, &[approve("anyone", "auto-policy")], "proposal", "p-x"));
        let reject = decision_json(&subject, "rejected", "anyone", "tty");
        assert!(!satisfied(&solo, &[reject], "proposal", "p-x"));
        let pair = parse_policy(br#"{"v":1,"review":{"minApprovals":2,"approvers":["principal:ann","principal:bo"]}}"#).unwrap();
        let ann = approve("ann", "tty");
        assert!(!satisfied(&pair, &[ann.clone(), ann.clone()], "proposal", "p-x"));
        assert!(!satisfied(&pair, &[ann.clone(), approve("cy", "tty")], "proposal", "p-x"));
        assert!(satisfied(&pair, &[ann, approve("bo", "tty")], "proposal", "p-x"));
        let roles = parse_policy(br#"{"v":1,"review":{"approvers":["role:owner"]}}"#).unwrap();
        assert!(!satisfied(&roles, &[approve("owner", "tty")], "proposal", "p-x"));
        assert_eq!(approved_principals(&[approve("ann", "tty")], "proposal", "p-x").len(), 1);
        assert_eq!(approved_principals(&[approve("ann", "tty")], "policy", "p-x").len(), 0);
    }

    #[test]
    fn a_decision_file_is_canonical_and_rewriting_the_same_decision_is_idempotent() {
        let (_dir, root) = workspace("review-decision-file");
        let decision = decision_json(&proposal_subject("p-a"), "approved", "me", "tty");
        let first = write_decision(&root, &decision).unwrap();
        let second = write_decision(&root, &decision).unwrap();
        assert_eq!(first, second);
        let text = read(&root.join(DECISION_DIR).join(format!("{first}.json")));
        assert!(text.contains(r#""outcome":"approved""#), "{text}");
        assert_eq!(list_decisions(&root).len(), 1);
        let items: Vec<Item> = pending_items(&root, None, &list_decisions(&root));
        assert!(items.is_empty());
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
            assert_eq!(body["findings"][0]["code"], "policy-changed-undecided", "{name}");
            assert_eq!(body["policy"]["source"], "base-commit", "{name}");
            assert_eq!(body["policy"]["headPolicyChanged"], true, "{name}");
            assert_eq!(body["policy"]["effective"]["mode"], "review", "{name}: the head file never governs");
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
        assert_eq!(body["notEvaluated"], json!(["transition-undecided", "fsck-failed"]));
        let relaxed = BASE_POLICY.replace(r#""mode":"review""#, r#""mode":"auto""#);
        write(&root.join(".napl/policy.json"), &relaxed);
        let (code, _) = run(&root, &["spec-sync", "--base-policy", "base-policy.json"]);
        assert_eq!(code, 1);
        let (_, hash) = load_policy_file(&root).unwrap();
        let subject = Subject {
            kind: "policy",
            id: hash.unwrap(),
        };
        write_decision(&root, &decision_json(&subject, "approved", "me", "auto-policy")).unwrap();
        assert_eq!(run(&root, &["spec-sync", "--base-policy", "base-policy.json"]).0, 1);
        write_decision(&root, &decision_json(&subject, "approved", "me", "tty")).unwrap();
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
            vec!["spec-sync", "--base-policy", "base-policy.json", "--base-policy-absent"],
        ] {
            let (code, body) = run(&root, &args);
            assert_eq!(code, 2, "{args:?}");
            assert_eq!(body["outcome"], "policy-input-absent");
        }
        let (code, body) = run(&root, &["spec-sync", "--base-policy-absent"]);
        assert_eq!((code, body["policy"]["source"].as_str()), (0, Some("base-absent")));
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
        assert_eq!((code, body["outcome"].as_str()), (24, Some("unsupported-version")));
    }

    #[test]
    fn spec_sync_reads_the_base_policy_from_standard_input_and_pending_proposals_follow_its_levels() {
        let (_dir, root) = workspace("review-spec-sync-pending");
        draft_proposal(&root, "p-open");
        let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], BASE_POLICY);
        assert_eq!(code, 1, "{body}");
        assert_eq!(body["findings"][0]["code"], "pending-proposals");
        assert_eq!(body["findings"][0]["state"], "proposed");
        assert_eq!(body["findings"][0]["level"], "fail");
        let lenient = BASE_POLICY.replace(r#""proposed":"fail""#, r#""proposed":"warn""#);
        let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], &lenient);
        assert_eq!((code, body["outcome"].as_str()), (0, Some("success")));
        assert_eq!(body["findings"][0]["level"], "warn");
        let subject = proposal_subject("p-open");
        write_decision(&root, &decision_json(&subject, "approved", "me", "tty")).unwrap();
        let (code, body) = piped(&root, &["spec-sync", "--base-policy", "-"], BASE_POLICY);
        assert_eq!(code, 0);
        assert_eq!(body["findings"][0]["state"], "approvedUnrealized");
        assert_eq!(body["findings"][0]["level"], "warn");
    }

    #[test]
    fn precommit_gates_only_the_policy_file_and_only_without_a_decision() {
        let (_dir, root) = workspace("review-precommit");
        write(&root.join(".napl/policy.json"), BASE_POLICY);
        let (code, body) = piped(&root, &["precommit"], "src/a.rs\nREADME.md\n");
        assert_eq!((code, body["outcome"].as_str(), body["checked"].as_u64()), (0, Some("success"), Some(2)));
        let (code, body) = piped(&root, &["precommit"], "src/a.rs\n.napl/policy.json\n");
        assert_eq!(code, 1);
        assert_eq!(body["outcome"], "policy-changed-undecided");
        assert!(body["detail"].as_str().unwrap().contains("policy"));
        let (_, hash) = load_policy_file(&root).unwrap();
        let subject = Subject {
            kind: "policy",
            id: hash.unwrap(),
        };
        write_decision(&root, &decision_json(&subject, "rejected", "me", "tty")).unwrap();
        assert_eq!(piped(&root, &["precommit"], ".napl/policy.json\n").0, 1);
        write_decision(&root, &decision_json(&subject, "approved", "me", "tty")).unwrap();
        assert_eq!(piped(&root, &["precommit"], "./.napl/policy.json\n").0, 0);
        write(&root.join(".napl/policy.json"), r#"{"v":1,"ci":{"pendingProposals":"fail"}}"#);
        let (code, body) = piped(&root, &["precommit"], ".napl/policy.json\n");
        assert_eq!((code, body["outcome"].as_str()), (36, Some("policy-invalid")));
    }

    #[test]
    fn review_refuses_without_a_terminal_and_writes_nothing() {
        let (_dir, root) = workspace("review-no-terminal");
        draft_proposal(&root, "p-open");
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
        assert!(!root.join(DECISION_DIR).exists());
    }

    #[cfg(target_os = "linux")]
    mod terminal {
        use std::io::{Read, Write as _};
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        use std::path::Path;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        pub struct Finished {
            pub code: Option<i32>,
            pub output: String,
        }

        fn open_pair() -> (OwnedFd, OwnedFd) {
            unsafe {
                let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
                assert!(master >= 0);
                assert_eq!(libc::grantpt(master), 0);
                assert_eq!(libc::unlockpt(master), 0);
                let mut name = [0; 128];
                assert_eq!(libc::ptsname_r(master, name.as_mut_ptr(), name.len()), 0);
                let slave = libc::open(name.as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
                assert!(slave >= 0);
                assert_eq!(libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK), 0);
                (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
            }
        }

        pub fn run(binary: &str, args: &[&str], cwd: &Path, envs: &[(&str, &str)], input: &str) -> Finished {
            let (master, slave) = open_pair();
            let slave = std::fs::File::from(slave);
            let mut command = Command::new(binary);
            command
                .args(args)
                .current_dir(cwd)
                .env_clear()
                .envs(envs.iter().copied())
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave));
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            drop(command);
            let mut master = std::fs::File::from(master);
            master.write_all(input.as_bytes()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut collected: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            let status = loop {
                while let Ok(read) = master.read(&mut chunk) {
                    if read == 0 {
                        break;
                    }
                    collected.extend_from_slice(&chunk[..read]);
                }
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                assert!(Instant::now() < deadline, "the child did not exit");
                std::thread::sleep(Duration::from_millis(10));
            };
            while let Ok(read) = master.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                collected.extend_from_slice(&chunk[..read]);
            }
            Finished {
                code: status.code(),
                output: String::from_utf8_lossy(&collected).into_owned(),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn review_refuses_at_a_pseudo_terminal_for_every_harness_marker_set() {
        let (_dir, root) = workspace("review-markers");
        draft_proposal(&root, "p-open");
        write(&root.join(".napl/policy.json"), BASE_POLICY);
        let harnesses: [(&str, &[(&str, &str)]); 5] = [
            ("claude-code", &[("CLAUDECODE", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")]),
            ("codex", &[("CODEX_SANDBOX", "seatbelt"), ("CODEX_MANAGED_BY_NPM", "1")]),
            ("cursor", &[("CURSOR_AGENT", "1"), ("CURSOR_TRACE_ID", "t")]),
            ("copilot", &[("COPILOT_AGENT", "1"), ("GITHUB_COPILOT_CLI", "1")]),
            ("generic", &[("NAPL_HARNESS", "generic")]),
        ];
        for (name, markers) in harnesses {
            let finished = terminal::run(&sut(), &["review"], &root, markers, "y\ny\ny\n");
            assert_eq!(finished.code, Some(37), "{name}: {}", finished.output);
            assert!(finished.output.contains(r#""reason":"harness-markers""#), "{name}: {}", finished.output);
        }
        assert!(!root.join(DECISION_DIR).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn review_sees_a_terminal_where_a_pseudo_terminal_is_the_controlling_one() {
        let (_dir, root) = workspace("review-terminal-seen");
        let finished = terminal::run(&sut(), &["review"], &root, &[("CLAUDECODE", "1")], "");
        assert_eq!(finished.code, Some(37), "{}", finished.output);
        assert!(!finished.output.contains("no-controlling-terminal"), "{}", finished.output);
    }
}
