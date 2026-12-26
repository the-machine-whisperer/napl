//! Receipts, evidence, the decision table, and candidate ingestion.

mod pure;

use std::collections::BTreeSet;

use pure::{entries_candidate, rust_candidate};
use napl::candidate::{default_limits, ingest, EntryKind, Limits, ScannedEntry};
use napl::canon::canonical_bytes;
use napl::decision::{decide, is_accepted, rejection, Arriving, Decision, Head};
use napl::error::{outcome_exit_code, OutcomeCode};
use napl::evidence::{
    check_evidence_bounds, evidence_slug, validate_evidence, EvidenceItem, EvidenceOutcome,
    CLAUDE_CLI_JSON, MAX_EVIDENCE_ITEMS, MAX_EVIDENCE_ITEM_BYTES,
};
use napl::receipt::{
    parse_receipt, receipt_hash, receipt_semantic_hash, reported_usage, Receipt, UNAVAILABLE,
};
use napl::target::builtin_target;
use napl::transaction::{check_candidate_shape, derive_commit};
use serde_json::{json, Value};

const HASH_A: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const HASH_B: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const HASH_C: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const HASH_D: &str = "4444444444444444444444444444444444444444444444444444444444444444";

fn receipt_value(reported: Value) -> Value {
    let candidate = rust_candidate("base", "pub fn greet() {}\n");
    let manifest: Vec<Value> = candidate
        .manifest
        .iter()
        .map(|(path, hash)| json!({ "hash": hash, "path": path }))
        .collect();
    json!({
        "baseStateKey": HASH_A,
        "baseStoreSnapshot": Value::Null,
        "baseWorkspaceHash": HASH_B,
        "candidateTreeHash": candidate.tree_hash,
        "inputKey": HASH_C,
        "module": "base",
        "outputManifest": manifest,
        "receiptVersion": 1,
        "reported": reported,
        "sliceHash": HASH_D,
        "target": "rust",
    })
}

fn parse(value: &Value) -> Result<Receipt, napl::error::CompilerError> {
    parse_receipt(&canonical_bytes(value))
}

#[test]
fn a_receipt_round_trips_its_required_fields() {
    let receipt = parse(&receipt_value(json!({}))).unwrap();
    assert_eq!(receipt.module, "base");
    assert_eq!(receipt.target, "rust");
    assert_eq!(receipt.input_key, HASH_C);
    assert_eq!(receipt.base_state_key, HASH_A);
    assert_eq!(receipt.base_store_snapshot, None);
    assert_eq!(receipt.output_manifest.len(), 2);
}

#[test]
fn an_unsupported_receipt_version_is_its_own_outcome() {
    let mut value = receipt_value(json!({}));
    value["receiptVersion"] = json!(9);
    assert_eq!(
        parse(&value).unwrap_err().code,
        OutcomeCode::UnsupportedVersion
    );
}

#[test]
fn a_receipt_field_that_is_not_an_object_name_is_rejected() {
    let mut value = receipt_value(json!({}));
    value["inputKey"] = json!("not-a-hash");
    assert_eq!(parse(&value).unwrap_err().code, OutcomeCode::InvalidReceipt);
}

#[test]
fn absent_telemetry_reads_as_unavailable_never_zero() {
    let receipt = parse(&receipt_value(json!({}))).unwrap();
    assert_eq!(reported_usage(&receipt), json!(UNAVAILABLE));
    for field in ["gates", "notes", "producer", "evidence"] {
        assert_eq!(receipt.reported[field], json!(UNAVAILABLE));
    }
}

#[test]
fn telemetry_differences_never_change_transition_identity() {
    let without = parse(&receipt_value(json!({}))).unwrap();
    let with = parse(&receipt_value(json!({
        "usage": { "input": 10, "model": "claude-opus-4-8", "output": 20 },
        "producer": "some-agent",
    })))
    .unwrap();

    assert_ne!(receipt_hash(&without), receipt_hash(&with));
    assert_eq!(
        receipt_semantic_hash(&without),
        receipt_semantic_hash(&with)
    );

    let target = builtin_target("rust").unwrap();
    let candidate = rust_candidate("base", "pub fn greet() {}\n");
    let a = derive_commit(
        &target,
        "crates/base",
        &without,
        &candidate,
        None,
        None,
        None,
    )
    .unwrap();
    let b = derive_commit(
        &target,
        "crates/base",
        &with,
        &candidate,
        None,
        None,
        None,
    )
    .unwrap();
    assert_eq!(a.transition_id, b.transition_id);
}

fn evidence(media_type: &str, body: &str) -> EvidenceItem {
    EvidenceItem {
        media_type: media_type.to_string(),
        body: body.to_string(),
    }
}

#[test]
fn a_valid_claude_cli_envelope_validates() {
    let item = evidence(
        CLAUDE_CLI_JSON,
        r#"{"type":"result","usage":{"input_tokens":1,"output_tokens":2}}"#,
    );
    assert_eq!(validate_evidence(&item), EvidenceOutcome::Validated);
}

#[test]
fn a_malformed_claude_cli_envelope_is_invalid_not_unsupported() {
    let item = evidence(CLAUDE_CLI_JSON, "{not json");
    assert_eq!(validate_evidence(&item), EvidenceOutcome::Invalid);
    assert_eq!(evidence_slug(EvidenceOutcome::Invalid), "invalid");
}

#[test]
fn a_well_formed_envelope_missing_its_counts_is_invalid() {
    let item = evidence(CLAUDE_CLI_JSON, r#"{"type":"result","usage":{}}"#);
    assert_eq!(validate_evidence(&item), EvidenceOutcome::Invalid);
}

#[test]
fn an_unknown_media_type_is_unsupported() {
    let item = evidence("application/x-unknown", "{}");
    assert_eq!(validate_evidence(&item), EvidenceOutcome::Unsupported);
    assert_eq!(evidence_slug(EvidenceOutcome::Unsupported), "unsupported");
}

#[test]
fn the_three_verdicts_are_distinguishable() {
    let outcomes: Vec<&str> = [
        evidence(
            CLAUDE_CLI_JSON,
            r#"{"type":"result","usage":{"input_tokens":1,"output_tokens":2}}"#,
        ),
        evidence(CLAUDE_CLI_JSON, "{malformed"),
        evidence("application/x-unknown", "{}"),
    ]
    .iter()
    .map(|item| evidence_slug(validate_evidence(item)))
    .collect();
    assert_eq!(outcomes, vec!["validated", "invalid", "unsupported"]);
}

#[test]
fn too_many_evidence_items_is_a_resource_limit() {
    let items: Vec<EvidenceItem> = (0..=MAX_EVIDENCE_ITEMS)
        .map(|_| evidence(CLAUDE_CLI_JSON, "{}"))
        .collect();
    assert_eq!(
        check_evidence_bounds(&items).unwrap_err().code,
        OutcomeCode::ResourceLimit
    );
}

#[test]
fn an_oversized_evidence_item_is_a_resource_limit() {
    let item = evidence(CLAUDE_CLI_JSON, &"x".repeat(MAX_EVIDENCE_ITEM_BYTES + 1));
    assert_eq!(
        check_evidence_bounds(&[item]).unwrap_err().code,
        OutcomeCode::ResourceLimit
    );
}

#[test]
fn a_receipt_exceeding_evidence_bounds_is_rejected_before_anything_publishes() {
    let oversized: Vec<Value> = (0..=MAX_EVIDENCE_ITEMS)
        .map(|_| json!({ "body": "{}", "mediaType": CLAUDE_CLI_JSON }))
        .collect();
    let error = parse(&receipt_value(json!({ "evidence": oversized }))).unwrap_err();
    assert_eq!(error.code, OutcomeCode::ResourceLimit);
    assert_eq!(outcome_exit_code(error.code), 23);
}

#[test]
fn a_parent_escaping_path_is_an_invalid_candidate() {
    let entries = vec![ScannedEntry {
        path: "../outside.rs".to_string(),
        kind: EntryKind::File,
        bytes: b"".to_vec(),
    }];
    let error = ingest(&entries, default_limits()).unwrap_err();
    assert_eq!(error.code, OutcomeCode::InvalidCandidate);
    assert_eq!(outcome_exit_code(error.code), 20);
}

#[test]
fn an_absolute_path_is_an_invalid_candidate() {
    let entries = vec![ScannedEntry {
        path: "/etc/passwd".to_string(),
        kind: EntryKind::File,
        bytes: b"".to_vec(),
    }];
    assert_eq!(
        ingest(&entries, default_limits()).unwrap_err().code,
        OutcomeCode::InvalidCandidate
    );
}

#[test]
fn a_link_is_an_invalid_candidate() {
    let entries = vec![ScannedEntry {
        path: "crates/base/src/lib.rs".to_string(),
        kind: EntryKind::Link,
        bytes: Vec::new(),
    }];
    assert_eq!(
        ingest(&entries, default_limits()).unwrap_err().code,
        OutcomeCode::InvalidCandidate
    );
}

#[test]
fn a_device_is_an_invalid_candidate() {
    let entries = vec![ScannedEntry {
        path: "crates/base/src/lib.rs".to_string(),
        kind: EntryKind::Device,
        bytes: Vec::new(),
    }];
    assert_eq!(
        ingest(&entries, default_limits()).unwrap_err().code,
        OutcomeCode::InvalidCandidate
    );
}

#[test]
fn paths_that_collide_after_normalization_are_rejected() {
    let entries = vec![
        ScannedEntry {
            path: "crates/base/src/lib.rs".to_string(),
            kind: EntryKind::File,
            bytes: b"a".to_vec(),
        },
        ScannedEntry {
            path: "crates/base/src/LIB.rs".to_string(),
            kind: EntryKind::File,
            bytes: b"b".to_vec(),
        },
    ];
    assert_eq!(
        ingest(&entries, default_limits()).unwrap_err().code,
        OutcomeCode::InvalidCandidate
    );
}

#[test]
fn an_oversized_entry_is_a_resource_limit() {
    let entries = vec![ScannedEntry {
        path: "crates/base/src/lib.rs".to_string(),
        kind: EntryKind::File,
        bytes: vec![0u8; 64],
    }];
    let limits = Limits {
        max_entries: 10,
        max_entry_bytes: 8,
        max_total_bytes: 1024,
    };
    assert_eq!(
        ingest(&entries, limits).unwrap_err().code,
        OutcomeCode::ResourceLimit
    );
}

#[test]
fn a_candidate_outside_the_placement_root_is_rejected() {
    let target = builtin_target("rust").unwrap();
    let candidate = rust_candidate("other", "pub fn greet() {}\n");
    let error = check_candidate_shape(&target, "crates/base", &candidate).unwrap_err();
    assert_eq!(error.code, OutcomeCode::InvalidCandidate);
}

#[test]
fn a_candidate_writing_outside_its_allowed_outputs_is_rejected() {
    let target = builtin_target("rust").unwrap();
    let candidate = entries_candidate(&[
        ("crates/base/src/api.rs".to_string(), "pub fn a() {}\n".to_string()),
        ("crates/base/README.md".to_string(), "hello\n".to_string()),
    ]);
    let error = check_candidate_shape(&target, "crates/base", &candidate).unwrap_err();
    assert_eq!(error.code, OutcomeCode::InvalidCandidate);
    assert!(error.detail.contains("not an allowed output"));
}

#[test]
fn a_candidate_containing_a_manifest_is_rejected() {
    let target = builtin_target("rust").unwrap();
    let candidate = entries_candidate(&[
        ("crates/base/Cargo.toml".to_string(), "[package]\n".to_string()),
        ("crates/base/src/api.rs".to_string(), "pub fn a() {}\n".to_string()),
    ]);
    let error = check_candidate_shape(&target, "crates/base", &candidate).unwrap_err();
    assert_eq!(error.code, OutcomeCode::InvalidCandidate);
    assert!(error.detail.contains("user-owned manifest"));
}

#[test]
fn ingestion_is_independent_of_scan_order() {
    let forward = vec![
        ScannedEntry {
            path: "crates/base/Cargo.toml".to_string(),
            kind: EntryKind::File,
            bytes: b"a".to_vec(),
        },
        ScannedEntry {
            path: "crates/base/src/lib.rs".to_string(),
            kind: EntryKind::File,
            bytes: b"b".to_vec(),
        },
    ];
    let mut backward = forward.clone();
    backward.reverse();
    assert_eq!(
        ingest(&forward, default_limits()).unwrap(),
        ingest(&backward, default_limits()).unwrap()
    );
}

fn arriving(input: &str, base_state: &str, snapshot: Option<&str>) -> Arriving {
    Arriving {
        input_key: input.to_string(),
        base_state_key: base_state.to_string(),
        base_snapshot: snapshot.map(str::to_string),
        write_set: ["module-state:rust/base".to_string()].into_iter().collect(),
    }
}

fn head(input: &str, base_state: &str, snapshot: Option<&str>, intervening: &[&str]) -> Head {
    Head {
        snapshot: snapshot.map(str::to_string),
        input_key: input.to_string(),
        base_state_key: base_state.to_string(),
        intervening_write_set: intervening.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn identities_reproducing_against_an_unmoved_head_installs() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_A, HASH_B, Some(HASH_C), &[]),
    );
    assert_eq!(decision, Decision::Install);
    assert!(is_accepted(&decision));
    assert!(rejection(&decision).is_none());
}

#[test]
fn a_moved_head_with_disjoint_footprints_rebases() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_A, HASH_B, Some(HASH_D), &["module-state:rust/other"]),
    );
    assert_eq!(decision, Decision::Rebase);
    assert!(is_accepted(&decision));
}

#[test]
fn a_moved_input_key_is_stale_input() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_D, HASH_B, Some(HASH_C), &[]),
    );
    let error = rejection(&decision).unwrap();
    assert_eq!(error.code, OutcomeCode::StaleInput);
    assert_eq!(outcome_exit_code(error.code), 10);
}

#[test]
fn a_moved_base_state_is_base_output_changed() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_A, HASH_D, Some(HASH_C), &[]),
    );
    let error = rejection(&decision).unwrap();
    assert_eq!(error.code, OutcomeCode::BaseOutputChanged);
    assert_eq!(outcome_exit_code(error.code), 11);
}

#[test]
fn an_overlapping_write_set_is_a_write_conflict() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_A, HASH_B, Some(HASH_D), &["module-state:rust/base"]),
    );
    let error = rejection(&decision).unwrap();
    assert_eq!(error.code, OutcomeCode::WriteConflict);
    assert_eq!(outcome_exit_code(error.code), 12);
}

#[test]
fn a_stale_input_is_reported_before_a_moved_base_output() {
    let decision = decide(
        &arriving(HASH_A, HASH_B, Some(HASH_C)),
        &head(HASH_D, HASH_D, Some(HASH_C), &[]),
    );
    assert_eq!(rejection(&decision).unwrap().code, OutcomeCode::StaleInput);
}

#[test]
fn the_exit_code_table_is_the_contracts_table() {
    let expected = [
        (OutcomeCode::Success, 0),
        (OutcomeCode::StaleInput, 10),
        (OutcomeCode::BaseOutputChanged, 11),
        (OutcomeCode::WriteConflict, 12),
        (OutcomeCode::LockContended, 13),
        (OutcomeCode::InvalidCandidate, 20),
        (OutcomeCode::InvalidReceipt, 21),
        (OutcomeCode::MappingIntegrity, 22),
        (OutcomeCode::ResourceLimit, 23),
        (OutcomeCode::UnsupportedVersion, 24),
        (OutcomeCode::StoreIntegrity, 25),
        (OutcomeCode::IoError, 26),
    ];
    for (code, expected_code) in expected {
        assert_eq!(outcome_exit_code(code), expected_code);
    }
}

#[test]
fn conflict_covers_read_sets_as_well_as_write_sets() {
    let ours_writes: BTreeSet<String> = ["module-state:rust/base".to_string()].into();
    let ours_reads: BTreeSet<String> = [format!("input-key:{HASH_A}")].into();
    let theirs_writes: BTreeSet<String> = ["module-state:rust/other".to_string()].into();
    let theirs_changed: BTreeSet<String> = [format!("input-key:{HASH_A}")].into();
    assert!(napl::decision::conflicts(
        &ours_writes,
        &ours_reads,
        &theirs_writes,
        &theirs_changed
    ));
    assert!(!napl::decision::conflicts(
        &ours_writes,
        &ours_reads,
        &theirs_writes,
        &BTreeSet::new()
    ));
}
