use super::*;
use serde_json::json;
use crate::store_hash::VerifiedObject;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const D: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const E: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
const F: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
const H1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const H2: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const H3: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const H4: &str = "4444444444444444444444444444444444444444444444444444444444444444";
const H5: &str = "5555555555555555555555555555555555555555555555555555555555555555";
const H6: &str = "6666666666666666666666666666666666666666666666666666666666666666";
const H7: &str = "7777777777777777777777777777777777777777777777777777777777777777";
const H8: &str = "8888888888888888888888888888888888888888888888888888888888888888";

const MS_MIN_NAME: &str = "ab63db013784f331f93f17786b8ea92f9a89736c44686ea112223ee03854dc94";
const MS_RICH_NAME: &str = "9dca13259e9b91d24853a8b187dd9b309b2e2bd2c614c2edec089da5ad2fa9af";
const EV_GEN_NAME: &str = "dc807c63cc0b542fde0132415814a66183931ce2b7334662dc8fb3810948ae9f";
const EV_LEGACY_NAME: &str = "fba5e4f9532e4dd01d1f9571b46afafced354533db1730806acb703643fd05f4";
const SNAP_NAME: &str = "cb82801a441f25b1a80aa310fe3d4b15c0c64cafff6b0be799c53d22649a1f64";
const EV_GEN_INT_NAME: &str = "17f796f1f623dc65d2f596336befb1e062c619ca1d6f87aa3e76245c5e37420e";
const DERIV_BOTH_NAME: &str = "2ac016d8ff0d0cd4f01ab9b383989ca448665cfc9fe14299d0d08e61a93cf56b";
const EV_GEN_OPPRES_NAME: &str = "d894b56fc66567fac5290b7ffda3ccddcad0295741a459de417510dc824ac474";
const EV_GEN_PROV_NAME: &str = "ba63bb11bc2e25378f533be8f8b5a019e12418f97c5050c068e28af75b391032";
const EV_GEN_PROV_CACHE_NAME: &str =
    "e1588ae3e90973e666629e4ec3873ed095a41df9806b9e229b16471c9acad3be";
const EV_GEN_PROV_UNKNOWN_NAME: &str =
    "6557d08b593fff22a1cbb29f5bdd7da893e42d87e42c3290043976668a00bbdf";
const EV_DERIV_PROV_NAME: &str = "d084c97dd4de38f5974f5f8dabfb63e060378b872d6e3483780209b115f95bce";

fn ms_min() -> ModuleState {
    ModuleState {
        prompt_blob: A.to_string(),
        block_index: B.to_string(),
        mapl: None,
        ir: None,
        targets: BTreeMap::new(),
    }
}

fn ms_rich() -> ModuleState {
    let mut targets = BTreeMap::new();
    targets.insert(
        "rust".to_string(),
        TargetArtifacts {
            generated_tree: E.to_string(),
            attribution: Some(F.to_string()),
        },
    );
    ModuleState {
        prompt_blob: A.to_string(),
        block_index: B.to_string(),
        mapl: Some(C.to_string()),
        ir: Some(D.to_string()),
        targets,
    }
}

fn ev_gen() -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: Some("rust".to_string()),
        ordinal: 5,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: Some(StateRef::State(H2.to_string())),
        state_after: Some(StateRef::State(H3.to_string())),
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome: GenOutcome::Ok,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: Vec::new(),
            provenance: None,
            usage: Vec::new(),
        }),
        attempt_id: None,
    }
}

fn ev_gen_with_provenance(provenance: Provenance) -> Event {
    Event {
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome: GenOutcome::Ok,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: Vec::new(),
            provenance: Some(provenance),
            usage: Vec::new(),
        }),
        ..ev_gen()
    }
}

fn ev_gen_usage() -> Event {
    Event {
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome: GenOutcome::Ok,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: Vec::new(),
            provenance: None,
            usage: vec![
                AttemptUsage {
                    attempt: 1,
                    outcome: "tests-failed".to_string(),
                    requested_model: "sonnet".to_string(),
                    resolved_model: "claude-sonnet-4-5".to_string(),
                    source: "frontmatter".to_string(),
                    engine: "claude".to_string(),
                    tokens: TokenUsage {
                        input: 1000,
                        output: 500,
                        cache_read: None,
                        cache_write: None,
                    },
                    cost_usd: Some("0.0525".to_string()),
                    duration_ms: 12345,
                    num_turns: 2,
                },
                AttemptUsage {
                    attempt: 2,
                    outcome: "ok".to_string(),
                    requested_model: "sonnet".to_string(),
                    resolved_model: "claude-sonnet-4-5".to_string(),
                    source: "frontmatter".to_string(),
                    engine: "claude".to_string(),
                    tokens: TokenUsage {
                        input: 2000,
                        output: 800,
                        cache_read: Some(4000),
                        cache_write: Some(200),
                    },
                    cost_usd: Some("0.12".to_string()),
                    duration_ms: 20000,
                    num_turns: 3,
                },
            ],
        }),
        ..ev_gen()
    }
}

fn ev_gen_prov() -> Event {
    ev_gen_with_provenance(Provenance {
        model: "claude-opus-4-8".to_string(),
        tokens: TokenUsage {
            input: 1000,
            output: 500,
            cache_read: None,
            cache_write: None,
        },
        estimated_cost_usd: Some("0.0525".to_string()),
        wall_ms: 12345,
        price_table_version: 1,
    })
}

fn ev_gen_prov_cache() -> Event {
    ev_gen_with_provenance(Provenance {
        model: "claude-opus-4-8".to_string(),
        tokens: TokenUsage {
            input: 1000,
            output: 500,
            cache_read: Some(2000),
            cache_write: Some(100),
        },
        estimated_cost_usd: Some("0.084".to_string()),
        wall_ms: 12345,
        price_table_version: 1,
    })
}

fn ev_gen_prov_unknown() -> Event {
    ev_gen_with_provenance(Provenance {
        model: "gpt-4o".to_string(),
        tokens: TokenUsage {
            input: 1000,
            output: 500,
            cache_read: None,
            cache_write: None,
        },
        estimated_cost_usd: None,
        wall_ms: 12345,
        price_table_version: 1,
    })
}

fn ev_deriv_prov() -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: Some("rust".to_string()),
        ordinal: 6,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: Some(StateRef::State(H2.to_string())),
        state_after: Some(StateRef::State(H3.to_string())),
        payload: EventPayload::Derivation(DerivationFields {
            derivation: "mapl".to_string(),
            outcome: DerivationOutcome::Ok,
            attempts: 1,
            error: String::new(),
            diagnostic: None,
            diagnostics: Vec::new(),
            provenance: Some(Provenance {
                model: "claude-sonnet-4-5".to_string(),
                tokens: TokenUsage {
                    input: 2000,
                    output: 800,
                    cache_read: None,
                    cache_write: None,
                },
                estimated_cost_usd: Some("0.018".to_string()),
                wall_ms: 4096,
                price_table_version: 1,
            }),
        }),
        attempt_id: None,
    }
}

fn ev_gen_int() -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: Some("rust".to_string()),
        ordinal: 5,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: Some(StateRef::State(H2.to_string())),
        state_after: Some(StateRef::State(H2.to_string())),
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome: GenOutcome::Interrupted,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: vec![H3.to_string()],
            provenance: None,
            usage: Vec::new(),
        }),
        attempt_id: Some("att-0001".to_string()),
    }
}

fn deriv_both() -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: None,
        ordinal: 6,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: Some(StateRef::State(H2.to_string())),
        state_after: Some(StateRef::State(H2.to_string())),
        payload: EventPayload::Derivation(DerivationFields {
            derivation: "mapl".to_string(),
            outcome: DerivationOutcome::Interrupted,
            attempts: 1,
            error: String::new(),
            diagnostic: Some(H5.to_string()),
            diagnostics: vec![H6.to_string(), H7.to_string()],
            provenance: None,
        }),
        attempt_id: Some("att-0002".to_string()),
    }
}

fn ev_gen_oppres() -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: Some("rust".to_string()),
        ordinal: 7,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: Some(StateRef::State(H2.to_string())),
        state_after: Some(StateRef::State(H2.to_string())),
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome: GenOutcome::Interrupted,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: vec!["vendor-sync".to_string()],
            provenance: None,
            usage: Vec::new(),
        }),
        attempt_id: Some("att-0003".to_string()),
    }
}

fn ev_legacy() -> Event {
    Event {
        parents: Vec::new(),
        module: "greeting".to_string(),
        target: None,
        ordinal: 1,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: String::new(),
        state_before: Some(StateRef::Unknown),
        state_after: Some(StateRef::Unknown),
        payload: EventPayload::Legacy(LegacyFields {
            original_line: H5.to_string(),
            classification: LegacyClassification::MissingPrefix,
        }),
        attempt_id: None,
    }
}

fn snap() -> Snapshot {
    let mut root = BTreeMap::new();
    root.insert(
        "greeting".to_string(),
        RootEntry {
            module_state: H7.to_string(),
            event_head: H8.to_string(),
        },
    );
    Snapshot {
        parents: vec![H6.to_string()],
        seq: 5,
        root,
    }
}

fn event_with(payload: EventPayload) -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: None,
        ordinal: 1,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: None,
        state_after: None,
        payload,
        attempt_id: None,
    }
}

fn gen_event(outcome: GenOutcome, before: Option<StateRef>, after: Option<StateRef>) -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: None,
        ordinal: 1,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: before,
        state_after: after,
        payload: EventPayload::Gen(GenFields {
            mode: GenMode::Full,
            outcome,
            attempts: 1,
            task_bundle: H4.to_string(),
            diagnostics: Vec::new(),
            provenance: None,
            usage: Vec::new(),
        }),
        attempt_id: None,
    }
}

fn derivation_event(
    outcome: DerivationOutcome,
    before: Option<StateRef>,
    after: Option<StateRef>,
) -> Event {
    Event {
        parents: vec![H1.to_string()],
        module: "greeting".to_string(),
        target: None,
        ordinal: 1,
        timestamp: "2026-07-25T00:00:00Z".to_string(),
        engine: "opus".to_string(),
        state_before: before,
        state_after: after,
        payload: EventPayload::Derivation(DerivationFields {
            derivation: "mapl".to_string(),
            outcome,
            attempts: 1,
            error: String::new(),
            diagnostic: None,
            diagnostics: Vec::new(),
            provenance: None,
        }),
        attempt_id: None,
    }
}

fn canonical_of<T: Serialize>(value: &T) -> Vec<u8> {
    store_hash::canonical_json(&serde_json::to_value(value).unwrap())
}

fn json_of<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap()
}

fn ms_rich_canonical() -> String {
    String::from("{\"blockIndex\":\"")
        + B
        + "\",\"ir\":\""
        + D
        + "\",\"mapl\":\""
        + C
        + "\",\"promptBlob\":\""
        + A
        + "\",\"targets\":{\"rust\":{\"attribution\":\""
        + F
        + "\",\"generatedTree\":\""
        + E
        + "\"}}}\n"
}

fn ms_min_canonical() -> String {
    String::from("{\"blockIndex\":\"") + B + "\",\"promptBlob\":\"" + A + "\",\"targets\":{}}\n"
}

fn ev_gen_canonical() -> String {
    String::from("{\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":5,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"mode\":\"full\",\"outcome\":\"ok\",\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H3
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn ev_legacy_canonical() -> String {
    String::from("{\"engine\":\"\",\"module\":\"greeting\",\"ordinal\":1,\"parents\":[],\"payload\":{\"fields\":{\"classification\":\"missing-prefix\",\"originalLine\":\"")
        + H5
        + "\"},\"kind\":\"legacy\"},\"stateAfter\":\"unknown\",\"stateBefore\":\"unknown\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn snap_canonical() -> String {
    String::from("{\"parents\":[\"")
        + H6
        + "\"],\"root\":{\"greeting\":{\"eventHead\":\""
        + H8
        + "\",\"moduleState\":\""
        + H7
        + "\"}},\"seq\":5}\n"
}

#[test]
fn ms_min_canonical_bytes_are_pinned() {
    assert_eq!(canonical_of(&ms_min()), ms_min_canonical().into_bytes());
}

#[test]
fn ms_min_object_name_is_pinned() {
    assert_eq!(module_state_object_name(&ms_min()), MS_MIN_NAME);
}

#[test]
fn ms_min_envelope_is_pinned() {
    let canonical = canonical_of(&ms_min());
    let envelope = store_hash::envelope_bytes(ObjectKind::ModuleState, &canonical);
    let mut expected = b"napl-store module-state v1 175\n".to_vec();
    expected.extend_from_slice(&canonical);
    assert_eq!(envelope, expected);
}

#[test]
fn ms_min_omits_mapl_and_ir_keys() {
    let canonical = String::from_utf8(canonical_of(&ms_min())).unwrap();
    assert!(!canonical.contains("\"mapl\""));
    assert!(!canonical.contains("\"ir\""));
}

#[test]
fn ev_legacy_omits_the_absent_target_key() {
    let canonical = String::from_utf8(canonical_of(&ev_legacy())).unwrap();
    assert!(!canonical.contains("\"target\""));
}

#[test]
fn ms_rich_canonical_bytes_are_pinned() {
    assert_eq!(canonical_of(&ms_rich()), ms_rich_canonical().into_bytes());
}

#[test]
fn ms_rich_object_name_is_pinned() {
    assert_eq!(module_state_object_name(&ms_rich()), MS_RICH_NAME);
}

#[test]
fn ev_gen_canonical_bytes_are_pinned() {
    assert_eq!(canonical_of(&ev_gen()), ev_gen_canonical().into_bytes());
}

#[test]
fn ev_gen_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_gen()), EV_GEN_NAME);
}

#[test]
fn ev_gen_envelope_is_pinned() {
    let canonical = canonical_of(&ev_gen());
    let envelope = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let mut expected = b"napl-store event v1 499\n".to_vec();
    expected.extend_from_slice(&canonical);
    assert_eq!(envelope, expected);
}

#[test]
fn ev_legacy_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_legacy()),
        ev_legacy_canonical().into_bytes()
    );
}

#[test]
fn ev_legacy_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_legacy()), EV_LEGACY_NAME);
}

#[test]
fn snap_canonical_bytes_are_pinned() {
    assert_eq!(canonical_of(&snap()), snap_canonical().into_bytes());
}

#[test]
fn snap_object_name_is_pinned() {
    assert_eq!(snapshot_object_name(&snap()), SNAP_NAME);
}

#[test]
fn module_state_round_trips_through_the_verifier() {
    let canonical = canonical_of(&ms_min());
    let name = module_state_object_name(&ms_min());
    let bytes = store_hash::envelope_bytes(ObjectKind::ModuleState, &canonical);
    let verified: VerifiedObject = store_hash::verify_object(&name, &bytes).unwrap();
    assert_eq!(verified.kind, ObjectKind::ModuleState);
}

#[test]
fn event_round_trips_through_the_verifier() {
    let canonical = canonical_of(&ev_gen());
    let name = event_object_name(&ev_gen());
    let bytes = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let verified: VerifiedObject = store_hash::verify_object(&name, &bytes).unwrap();
    assert_eq!(verified.kind, ObjectKind::Event);
}

#[test]
fn snapshot_round_trips_through_the_verifier() {
    let canonical = canonical_of(&snap());
    let name = snapshot_object_name(&snap());
    let bytes = store_hash::envelope_bytes(ObjectKind::Snapshot, &canonical);
    let verified: VerifiedObject = store_hash::verify_object(&name, &bytes).unwrap();
    assert_eq!(verified.kind, ObjectKind::Snapshot);
}

#[test]
fn gen_mode_full_renders_full() {
    assert_eq!(json_of(&GenMode::Full), json!("full"));
}

#[test]
fn gen_mode_incremental_renders_incremental() {
    assert_eq!(json_of(&GenMode::Incremental), json!("incremental"));
}

#[test]
fn gen_mode_force_renders_force() {
    assert_eq!(json_of(&GenMode::Force), json!("force"));
}

#[test]
fn gen_outcome_ok_renders_ok() {
    assert_eq!(json_of(&GenOutcome::Ok), json!("ok"));
}

#[test]
fn gen_outcome_failed_renders_failed() {
    assert_eq!(json_of(&GenOutcome::Failed), json!("failed"));
}

#[test]
fn gen_outcome_interrupted_renders_interrupted() {
    assert_eq!(json_of(&GenOutcome::Interrupted), json!("interrupted"));
}

#[test]
fn derivation_outcome_ok_renders_ok() {
    assert_eq!(json_of(&DerivationOutcome::Ok), json!("ok"));
}

#[test]
fn derivation_outcome_retried_renders_retried() {
    assert_eq!(json_of(&DerivationOutcome::Retried), json!("retried"));
}

#[test]
fn derivation_outcome_failed_renders_failed() {
    assert_eq!(json_of(&DerivationOutcome::Failed), json!("failed"));
}

#[test]
fn derivation_outcome_interrupted_renders_interrupted() {
    assert_eq!(
        json_of(&DerivationOutcome::Interrupted),
        json!("interrupted")
    );
}

#[test]
fn legacy_classification_exact_renders_exact() {
    assert_eq!(json_of(&LegacyClassification::Exact), json!("exact"));
}

#[test]
fn legacy_classification_missing_prefix_renders_missing_prefix() {
    assert_eq!(
        json_of(&LegacyClassification::MissingPrefix),
        json!("missing-prefix")
    );
}

#[test]
fn legacy_classification_inconsistent_before_renders_inconsistent_before() {
    assert_eq!(
        json_of(&LegacyClassification::InconsistentBefore),
        json!("inconsistent-before")
    );
}

#[test]
fn legacy_classification_inconsistent_after_renders_inconsistent_after() {
    assert_eq!(
        json_of(&LegacyClassification::InconsistentAfter),
        json!("inconsistent-after")
    );
}

#[test]
fn legacy_classification_unreconstructable_renders_unreconstructable() {
    assert_eq!(
        json_of(&LegacyClassification::Unreconstructable),
        json!("unreconstructable")
    );
}

#[test]
fn payload_gen_renders_kind_gen() {
    let payload = EventPayload::Gen(GenFields {
        mode: GenMode::Full,
        outcome: GenOutcome::Ok,
        attempts: 1,
        task_bundle: H4.to_string(),
        diagnostics: Vec::new(),
        provenance: None,
        usage: Vec::new(),
    });
    assert_eq!(json_of(&payload)["kind"], json!("gen"));
}

#[test]
fn payload_reword_renders_kind_reword() {
    let payload = EventPayload::Reword(RewordFields {
        verdict: "accepted".to_string(),
        batch_id: "batch-1".to_string(),
        bundle: H4.to_string(),
    });
    assert_eq!(json_of(&payload)["kind"], json!("reword"));
}

#[test]
fn payload_reconcile_renders_kind_reconcile() {
    let payload = EventPayload::Reconcile(ReconcileFields {
        drift_summary: "one file drifted".to_string(),
        amendment_bundle: H4.to_string(),
    });
    assert_eq!(json_of(&payload)["kind"], json!("reconcile"));
}

#[test]
fn payload_move_renders_kind_move() {
    let payload = EventPayload::Move(MoveFields {
        context: "src/greeting.rs".to_string(),
    });
    assert_eq!(json_of(&payload)["kind"], json!("move"));
}

#[test]
fn payload_derivation_renders_kind_derivation() {
    let payload = EventPayload::Derivation(DerivationFields {
        derivation: "mapl".to_string(),
        outcome: DerivationOutcome::Ok,
        attempts: 1,
        error: String::new(),
        diagnostic: None,
        diagnostics: Vec::new(),
        provenance: None,
    });
    assert_eq!(json_of(&payload)["kind"], json!("derivation"));
}

#[test]
fn payload_audit_renders_kind_audit() {
    let payload = EventPayload::Audit(AuditFields { noop: true });
    assert_eq!(json_of(&payload)["kind"], json!("audit"));
}

#[test]
fn payload_revert_renders_kind_revert() {
    let payload = EventPayload::Revert(RevertFields {
        reason: "bad gen".to_string(),
    });
    assert_eq!(json_of(&payload)["kind"], json!("revert"));
}

#[test]
fn payload_legacy_renders_kind_legacy() {
    let payload = EventPayload::Legacy(LegacyFields {
        original_line: H5.to_string(),
        classification: LegacyClassification::Exact,
    });
    assert_eq!(json_of(&payload)["kind"], json!("legacy"));
}

#[test]
fn state_ref_state_serializes_as_a_bare_hash_string() {
    assert_eq!(json_of(&StateRef::State(H2.to_string())), json!(H2));
}

#[test]
fn state_ref_unknown_serializes_as_the_literal_unknown() {
    assert_eq!(json_of(&StateRef::Unknown), json!("unknown"));
}

#[test]
fn state_ref_deserializes_unknown_to_the_sentinel() {
    let parsed: StateRef = serde_json::from_value(json!("unknown")).unwrap();
    assert_eq!(parsed, StateRef::Unknown);
}

#[test]
fn state_ref_deserializes_any_other_string_to_a_state() {
    let parsed: StateRef = serde_json::from_value(json!(H2)).unwrap();
    assert_eq!(parsed, StateRef::State(H2.to_string()));
}

#[test]
fn absent_and_unknown_and_known_states_stay_distinct() {
    let absent: Option<StateRef> = None;
    let unknown = Some(StateRef::Unknown);
    let known = Some(StateRef::State(H2.to_string()));

    assert_eq!(absent, None);
    assert_eq!(unknown, Some(StateRef::Unknown));
    assert_eq!(known, Some(StateRef::State(H2.to_string())));
    assert_ne!(absent, unknown);
    assert_ne!(absent, known);
    assert_ne!(unknown, known);
}

#[test]
fn ms_min_validates() {
    assert_eq!(validate_module_state(json_of(&ms_min())).unwrap(), ms_min());
}

#[test]
fn ms_rich_validates() {
    assert_eq!(
        validate_module_state(json_of(&ms_rich())).unwrap(),
        ms_rich()
    );
}

#[test]
fn ev_gen_validates() {
    assert_eq!(validate_event(json_of(&ev_gen())).unwrap(), ev_gen());
}

#[test]
fn ev_legacy_validates() {
    assert_eq!(validate_event(json_of(&ev_legacy())).unwrap(), ev_legacy());
}

#[test]
fn snap_validates() {
    assert_eq!(validate_snapshot(json_of(&snap())).unwrap(), snap());
}

#[test]
fn reword_event_round_trips_equal() {
    let event = event_with(EventPayload::Reword(RewordFields {
        verdict: "approved".to_string(),
        batch_id: H1.to_string(),
        bundle: H4.to_string(),
    }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

#[test]
fn reconcile_event_round_trips_equal() {
    let event = event_with(EventPayload::Reconcile(ReconcileFields {
        drift_summary: "one file".to_string(),
        amendment_bundle: H4.to_string(),
    }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

#[test]
fn move_event_round_trips_equal() {
    let event = event_with(EventPayload::Move(MoveFields {
        context: "relocated greeting.rs".to_string(),
    }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

#[test]
fn audit_event_round_trips_equal() {
    let event = event_with(EventPayload::Audit(AuditFields { noop: true }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

#[test]
fn revert_event_round_trips_equal() {
    let event = event_with(EventPayload::Revert(RevertFields {
        reason: "superseded by newer gen".to_string(),
    }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

#[test]
fn derivation_event_round_trips_equal() {
    let event = event_with(EventPayload::Derivation(DerivationFields {
        derivation: "mapl".to_string(),
        outcome: DerivationOutcome::Ok,
        attempts: 1,
        error: String::new(),
        diagnostic: None,
        diagnostics: Vec::new(),
        provenance: None,
    }));
    assert_eq!(validate_event(json_of(&event)).unwrap(), event);
}

fn assert_malformed(result: Result<impl std::fmt::Debug, StoreObjectError>) {
    match result {
        Err(StoreObjectError::Malformed(_)) => {}
        other => panic!("expected Malformed, got {other:?}"),
    }
}

#[test]
fn unknown_module_state_field_is_malformed() {
    let mut value = json_of(&ms_min());
    value["bogus"] = json!(1);
    assert_malformed(validate_module_state(value));
}

#[test]
fn missing_prompt_blob_is_malformed() {
    let mut value = json_of(&ms_min());
    value.as_object_mut().unwrap().remove("promptBlob");
    assert_malformed(validate_module_state(value));
}

#[test]
fn missing_block_index_is_malformed() {
    let mut value = json_of(&ms_min());
    value.as_object_mut().unwrap().remove("blockIndex");
    assert_malformed(validate_module_state(value));
}

#[test]
fn wrong_typed_targets_is_malformed() {
    let mut value = json_of(&ms_min());
    value["targets"] = json!([]);
    assert_malformed(validate_module_state(value));
}

#[test]
fn unknown_target_artifacts_field_is_malformed() {
    let mut value = json_of(&ms_rich());
    value["targets"]["rust"]["bogus"] = json!(1);
    assert_malformed(validate_module_state(value));
}

#[test]
fn unknown_top_level_event_field_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_payload_fields_field_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_payload_wrapper_sibling_key_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_kind_token_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["kind"] = json!("frobnicate");
    assert_malformed(validate_event(value));
}

#[test]
fn wrong_typed_ordinal_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["ordinal"] = json!("5");
    assert_malformed(validate_event(value));
}

#[test]
fn largest_u64_ordinal_is_accepted() {
    let mut value = json_of(&ev_gen());
    value["ordinal"] = json!(18446744073709551615u64);
    assert_eq!(validate_event(value).unwrap().ordinal, 18446744073709551615);
}

#[test]
fn ordinal_over_the_u64_range_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["ordinal"] = serde_json::from_str("18446744073709551616").unwrap();
    assert_malformed(validate_event(value));
}

#[test]
fn largest_u32_attempts_is_accepted() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["attempts"] = json!(4294967295u32);
    let event = validate_event(value).unwrap();
    match event.payload {
        EventPayload::Gen(fields) => assert_eq!(fields.attempts, 4294967295),
        other => panic!("expected a gen payload, got {other:?}"),
    }
}

#[test]
fn attempts_over_the_u32_range_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["attempts"] = json!(4294967296u64);
    assert_malformed(validate_event(value));
}

#[test]
fn largest_u64_seq_is_accepted() {
    let mut value = json_of(&snap());
    value["seq"] = json!(18446744073709551615u64);
    assert_eq!(validate_snapshot(value).unwrap().seq, 18446744073709551615);
}

#[test]
fn seq_over_the_u64_range_is_malformed() {
    let mut value = json_of(&snap());
    value["seq"] = serde_json::from_str("18446744073709551616").unwrap();
    assert_malformed(validate_snapshot(value));
}

#[test]
fn unknown_gen_mode_token_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["mode"] = json!("bogus");
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_gen_outcome_token_is_malformed() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["outcome"] = json!("bogus");
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_derivation_outcome_token_is_malformed() {
    let mut value = json_of(&derivation_event(DerivationOutcome::Ok, None, None));
    value["payload"]["fields"]["outcome"] = json!("bogus");
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_legacy_classification_token_is_malformed() {
    let mut value = json_of(&ev_legacy());
    value["payload"]["fields"]["classification"] = json!("bogus");
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_snapshot_top_level_field_is_malformed() {
    let mut value = json_of(&snap());
    value["bogus"] = json!(1);
    assert_malformed(validate_snapshot(value));
}

#[test]
fn unknown_root_entry_field_is_malformed() {
    let mut value = json_of(&snap());
    value["root"]["greeting"]["bogus"] = json!(1);
    assert_malformed(validate_snapshot(value));
}

#[test]
fn malformed_prompt_blob_is_rejected() {
    let mut value = json_of(&ms_min());
    value["promptBlob"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_block_index_is_rejected() {
    let mut value = json_of(&ms_min());
    value["blockIndex"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_mapl_is_rejected() {
    let mut value = json_of(&ms_rich());
    value["mapl"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_ir_is_rejected() {
    let mut value = json_of(&ms_rich());
    value["ir"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_generated_tree_is_rejected() {
    let mut value = json_of(&ms_rich());
    value["targets"]["rust"]["generatedTree"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_attribution_is_rejected() {
    let mut value = json_of(&ms_rich());
    value["targets"]["rust"]["attribution"] = json!("xyz");
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_event_parent_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["parents"] = json!(["xyz"]);
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_state_before_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["stateBefore"] = json!("xyz");
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_state_after_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["stateAfter"] = json!("xyz");
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_task_bundle_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["payload"]["fields"]["taskBundle"] = json!("xyz");
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_reword_bundle_is_rejected() {
    let event = event_with(EventPayload::Reword(RewordFields {
        verdict: "accepted".to_string(),
        batch_id: "batch-1".to_string(),
        bundle: "xyz".to_string(),
    }));
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_amendment_bundle_is_rejected() {
    let event = event_with(EventPayload::Reconcile(ReconcileFields {
        drift_summary: "one file drifted".to_string(),
        amendment_bundle: "xyz".to_string(),
    }));
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_diagnostic_is_rejected() {
    let event = event_with(EventPayload::Derivation(DerivationFields {
        derivation: "mapl".to_string(),
        outcome: DerivationOutcome::Ok,
        attempts: 1,
        error: String::new(),
        diagnostic: Some("xyz".to_string()),
        diagnostics: Vec::new(),
        provenance: None,
    }));
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_original_line_is_rejected() {
    let mut value = json_of(&ev_legacy());
    value["payload"]["fields"]["originalLine"] = json!("xyz");
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_snapshot_parent_is_rejected() {
    let mut value = json_of(&snap());
    value["parents"] = json!(["xyz"]);
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_root_module_state_is_rejected() {
    let mut value = json_of(&snap());
    value["root"]["greeting"]["moduleState"] = json!("xyz");
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn malformed_root_event_head_is_rejected() {
    let mut value = json_of(&snap());
    value["root"]["greeting"]["eventHead"] = json!("xyz");
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn uppercase_hash_is_rejected() {
    let mut value = json_of(&ms_min());
    value["promptBlob"] = json!("A".repeat(64));
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::MalformedHash
    );
}

#[test]
fn empty_target_key_is_rejected() {
    let mut value = json_of(&ms_rich());
    let targets = value["targets"].as_object_mut().unwrap();
    let record = targets.remove("rust").unwrap();
    targets.insert(String::new(), record);
    assert_eq!(
        validate_module_state(value).unwrap_err(),
        StoreObjectError::EmptyKey
    );
}

#[test]
fn empty_root_key_is_rejected() {
    let mut value = json_of(&snap());
    let root = value["root"].as_object_mut().unwrap();
    let entry = root.remove("greeting").unwrap();
    root.insert(String::new(), entry);
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::EmptyKey
    );
}

#[test]
fn empty_module_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["module"] = json!("");
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::EmptyModule
    );
}

#[test]
fn zero_ordinal_is_rejected() {
    let mut value = json_of(&ev_gen());
    value["ordinal"] = json!(0);
    assert_eq!(
        validate_event(value).unwrap_err(),
        StoreObjectError::InvalidOrdinal
    );
}

#[cfg(not(feature = "proto-merge"))]
#[test]
fn zero_parents_is_an_invalid_snapshot_parent_count() {
    let mut value = json_of(&snap());
    value["parents"] = json!([]);
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::InvalidParentCount
    );
}

#[cfg(feature = "proto-merge")]
#[test]
fn zero_parents_is_a_root_snapshot_under_proto_merge() {
    let mut value = json_of(&snap());
    value["parents"] = json!([]);
    assert_eq!(validate_snapshot(value).unwrap().parents.len(), 0);
}

#[cfg(feature = "proto-merge")]
#[test]
fn two_parents_is_a_merge_snapshot_under_proto_merge() {
    let mut value = json_of(&snap());
    value["parents"] = json!([H6, H7]);
    assert_eq!(validate_snapshot(value).unwrap().parents.len(), 2);
}

#[test]
fn three_parents_is_an_invalid_snapshot_parent_count() {
    let mut value = json_of(&snap());
    value["parents"] = json!([H6, H7, H8]);
    assert_eq!(
        validate_snapshot(value).unwrap_err(),
        StoreObjectError::InvalidParentCount
    );
}

#[test]
fn two_parent_merge_snapshot_round_trips_equal() {
    let mut root = BTreeMap::new();
    root.insert(
        "greeting".to_string(),
        RootEntry {
            module_state: H7.to_string(),
            event_head: H8.to_string(),
        },
    );
    let merge = Snapshot {
        parents: vec![H6.to_string(), H7.to_string()],
        seq: 6,
        root,
    };
    assert_eq!(validate_snapshot(json_of(&merge)).unwrap(), merge);
}

#[test]
fn failed_gen_with_equal_states_is_accepted() {
    let event = gen_event(
        GenOutcome::Failed,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H2.to_string())),
    );
    assert!(validate_event(json_of(&event)).is_ok());
}

#[test]
fn failed_gen_with_both_states_absent_is_accepted() {
    let event = gen_event(GenOutcome::Failed, None, None);
    assert!(validate_event(json_of(&event)).is_ok());
}

#[test]
fn retried_derivation_may_advance() {
    let event = derivation_event(
        DerivationOutcome::Retried,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert!(validate_event(json_of(&event)).is_ok());
}

#[test]
fn ok_gen_may_advance() {
    let event = gen_event(
        GenOutcome::Ok,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert!(validate_event(json_of(&event)).is_ok());
}

#[test]
fn failed_gen_with_mismatched_states_is_rejected() {
    let event = gen_event(
        GenOutcome::Failed,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::NonAdvancingOutcome
    );
}

#[test]
fn interrupted_gen_with_mismatched_states_is_rejected() {
    let event = gen_event(
        GenOutcome::Interrupted,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::NonAdvancingOutcome
    );
}

#[test]
fn failed_derivation_with_mismatched_states_is_rejected() {
    let event = derivation_event(
        DerivationOutcome::Failed,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::NonAdvancingOutcome
    );
}

#[test]
fn interrupted_derivation_with_mismatched_states_is_rejected() {
    let event = derivation_event(
        DerivationOutcome::Interrupted,
        Some(StateRef::State(H2.to_string())),
        Some(StateRef::State(H3.to_string())),
    );
    assert_eq!(
        validate_event(json_of(&event)).unwrap_err(),
        StoreObjectError::NonAdvancingOutcome
    );
}

#[test]
fn derivation_error_defaults_to_the_empty_string() {
    let mut value = json_of(&derivation_event(DerivationOutcome::Ok, None, None));
    value["payload"]["fields"]
        .as_object_mut()
        .unwrap()
        .remove("error");
    let event = validate_event(value).unwrap();
    match event.payload {
        EventPayload::Derivation(fields) => assert_eq!(fields.error, ""),
        other => panic!("expected a derivation payload, got {other:?}"),
    }
}

#[test]
fn empty_targets_serialize_as_an_empty_object() {
    assert_eq!(json_of(&ms_min())["targets"], json!({}));
}

#[test]
fn empty_parents_serialize_as_an_empty_array() {
    assert_eq!(json_of(&ev_legacy())["parents"], json!([]));
}

fn ev_gen_int_canonical() -> String {
    String::from("{\"attemptId\":\"att-0001\",\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":5,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"diagnostics\":[\""
        + H3
        + "\"],\"mode\":\"full\",\"outcome\":\"interrupted\",\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H2
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn deriv_both_canonical() -> String {
    String::from("{\"attemptId\":\"att-0002\",\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":6,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"derivation\":\"mapl\",\"diagnostic\":\""
        + H5
        + "\",\"diagnostics\":[\""
        + H6
        + "\",\""
        + H7
        + "\"],\"error\":\"\",\"outcome\":\"interrupted\"},\"kind\":\"derivation\"},\"stateAfter\":\""
        + H2
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn ev_gen_oppres_canonical() -> String {
    String::from("{\"attemptId\":\"att-0003\",\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":7,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"diagnostics\":[\"vendor-sync\"],\"mode\":\"full\",\"outcome\":\"interrupted\",\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H2
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn ev_gen_prov_canonical() -> String {
    String::from("{\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":5,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"mode\":\"full\",\"outcome\":\"ok\",\"provenance\":{\"estimatedCostUsd\":\"0.0525\",\"model\":\"claude-opus-4-8\",\"priceTableVersion\":1,\"tokens\":{\"input\":1000,\"output\":500},\"wallMs\":12345},\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H3
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn ev_gen_prov_cache_canonical() -> String {
    String::from("{\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":5,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"mode\":\"full\",\"outcome\":\"ok\",\"provenance\":{\"estimatedCostUsd\":\"0.084\",\"model\":\"claude-opus-4-8\",\"priceTableVersion\":1,\"tokens\":{\"cacheRead\":2000,\"cacheWrite\":100,\"input\":1000,\"output\":500},\"wallMs\":12345},\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H3
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

fn ev_gen_prov_unknown_canonical() -> String {
    String::from("{\"engine\":\"opus\",\"module\":\"greeting\",\"ordinal\":5,\"parents\":[\"")
        + H1
        + "\"],\"payload\":{\"fields\":{\"attempts\":1,\"mode\":\"full\",\"outcome\":\"ok\",\"provenance\":{\"model\":\"gpt-4o\",\"priceTableVersion\":1,\"tokens\":{\"input\":1000,\"output\":500},\"wallMs\":12345},\"taskBundle\":\""
        + H4
        + "\"},\"kind\":\"gen\"},\"stateAfter\":\""
        + H3
        + "\",\"stateBefore\":\""
        + H2
        + "\",\"target\":\"rust\",\"timestamp\":\"2026-07-25T00:00:00Z\"}\n"
}

#[test]
fn ev_gen_omits_the_empty_diagnostics_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen())).unwrap();
    assert!(!canonical.contains("\"diagnostics\""));
}

#[test]
fn ev_gen_omits_the_absent_attempt_id_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen())).unwrap();
    assert!(!canonical.contains("\"attemptId\""));
}

#[test]
fn ok_derivation_omits_the_empty_diagnostics_key() {
    let event = derivation_event(DerivationOutcome::Ok, None, None);
    let canonical = String::from_utf8(canonical_of(&event)).unwrap();
    assert!(!canonical.contains("\"diagnostics\""));
}

#[test]
fn ev_gen_int_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_gen_int()),
        ev_gen_int_canonical().into_bytes()
    );
}

#[test]
fn ev_gen_int_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_gen_int()), EV_GEN_INT_NAME);
}

#[test]
fn ev_gen_int_envelope_is_pinned() {
    let canonical = canonical_of(&ev_gen_int());
    let envelope = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let mut expected = b"napl-store event v1 614\n".to_vec();
    expected.extend_from_slice(&canonical);
    assert_eq!(envelope, expected);
}

#[test]
fn ev_gen_int_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_gen_int())).unwrap(),
        ev_gen_int()
    );
}

#[test]
fn deriv_both_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&deriv_both()),
        deriv_both_canonical().into_bytes()
    );
}

#[test]
fn deriv_both_object_name_is_pinned() {
    assert_eq!(event_object_name(&deriv_both()), DERIV_BOTH_NAME);
}

#[test]
fn deriv_both_round_trips_equal() {
    let recovered = validate_event(json_of(&deriv_both())).unwrap();
    assert_eq!(recovered, deriv_both());
    match recovered.payload {
        EventPayload::Derivation(fields) => {
            assert_eq!(fields.diagnostic, Some(H5.to_string()));
            assert_eq!(fields.diagnostics, vec![H6.to_string(), H7.to_string()]);
        }
        other => panic!("expected a derivation payload, got {other:?}"),
    }
}

#[test]
fn ev_gen_oppres_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_gen_oppres()),
        ev_gen_oppres_canonical().into_bytes()
    );
}

#[test]
fn ev_gen_oppres_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_gen_oppres()), EV_GEN_OPPRES_NAME);
}

#[test]
fn ev_gen_oppres_is_accepted_with_its_non_hash_diagnostics_entry() {
    assert_eq!(
        validate_event(json_of(&ev_gen_oppres())).unwrap(),
        ev_gen_oppres()
    );
}

#[test]
fn ev_gen_omits_the_absent_provenance_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen())).unwrap();
    assert!(!canonical.contains("\"provenance\""));
}

#[test]
fn ev_gen_prov_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_gen_prov()),
        ev_gen_prov_canonical().into_bytes()
    );
}

#[test]
fn ev_gen_prov_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_gen_prov()), EV_GEN_PROV_NAME);
}

#[test]
fn ev_gen_prov_envelope_is_pinned() {
    let canonical = canonical_of(&ev_gen_prov());
    let envelope = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let mut expected = b"napl-store event v1 642\n".to_vec();
    expected.extend_from_slice(&canonical);
    assert_eq!(envelope, expected);
}

#[test]
fn ev_gen_prov_round_trips_through_the_verifier() {
    let canonical = canonical_of(&ev_gen_prov());
    let name = event_object_name(&ev_gen_prov());
    let bytes = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let verified: VerifiedObject = store_hash::verify_object(&name, &bytes).unwrap();
    assert_eq!(verified.kind, ObjectKind::Event);
}

#[test]
fn ev_gen_prov_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_gen_prov())).unwrap(),
        ev_gen_prov()
    );
}

#[test]
fn ev_gen_prov_cache_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_gen_prov_cache()),
        ev_gen_prov_cache_canonical().into_bytes()
    );
}

#[test]
fn ev_gen_prov_cache_object_name_is_pinned() {
    assert_eq!(
        event_object_name(&ev_gen_prov_cache()),
        EV_GEN_PROV_CACHE_NAME
    );
}

#[test]
fn ev_gen_prov_cache_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_gen_prov_cache())).unwrap(),
        ev_gen_prov_cache()
    );
}

#[test]
fn ev_gen_prov_unknown_canonical_bytes_are_pinned() {
    assert_eq!(
        canonical_of(&ev_gen_prov_unknown()),
        ev_gen_prov_unknown_canonical().into_bytes()
    );
}

#[test]
fn ev_gen_prov_unknown_object_name_is_pinned() {
    assert_eq!(
        event_object_name(&ev_gen_prov_unknown()),
        EV_GEN_PROV_UNKNOWN_NAME
    );
}

#[test]
fn ev_gen_prov_unknown_omits_the_estimated_cost_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen_prov_unknown())).unwrap();
    assert!(!canonical.contains("\"estimatedCostUsd\""));
}

#[test]
fn ev_gen_prov_unknown_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_gen_prov_unknown())).unwrap(),
        ev_gen_prov_unknown()
    );
}

#[test]
fn ev_deriv_prov_object_name_is_pinned() {
    assert_eq!(event_object_name(&ev_deriv_prov()), EV_DERIV_PROV_NAME);
}

#[test]
fn ev_deriv_prov_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_deriv_prov())).unwrap(),
        ev_deriv_prov()
    );
}

#[test]
fn estimate_cost_prices_a_known_model() {
    let tokens = TokenUsage {
        input: 1000,
        output: 500,
        cache_read: None,
        cache_write: None,
    };
    assert_eq!(
        estimate_cost("claude-opus-4-8", &tokens),
        Some("0.0525".to_string())
    );
}

#[test]
fn estimate_cost_of_zero_tokens_renders_a_bare_zero() {
    let tokens = TokenUsage {
        input: 0,
        output: 0,
        cache_read: None,
        cache_write: None,
    };
    assert_eq!(
        estimate_cost("claude-opus-4-8", &tokens),
        Some("0".to_string())
    );
}

#[test]
fn estimate_cost_of_a_whole_dollar_total_renders_a_bare_integer() {
    let tokens = TokenUsage {
        input: 1000000,
        output: 1000000,
        cache_read: None,
        cache_write: None,
    };
    assert_eq!(
        estimate_cost("claude-sonnet-4-5", &tokens),
        Some("18".to_string())
    );
}

#[test]
fn estimate_cost_folds_cache_tokens_into_the_input_rate() {
    let tokens = TokenUsage {
        input: 1000,
        output: 500,
        cache_read: Some(2000),
        cache_write: Some(100),
    };
    assert_eq!(
        estimate_cost("claude-opus-4-8", &tokens),
        Some("0.084".to_string())
    );
}

#[test]
fn estimate_cost_of_an_unknown_model_is_none() {
    let tokens = TokenUsage {
        input: 1000,
        output: 500,
        cache_read: None,
        cache_write: None,
    };
    assert_eq!(estimate_cost("gpt-4o", &tokens), None);
}

#[test]
fn provenance_from_usage_stamps_the_cost_and_the_table_version() {
    let tokens = TokenUsage {
        input: 1000,
        output: 500,
        cache_read: None,
        cache_write: None,
    };
    let record = provenance_from_usage("claude-opus-4-8".to_string(), tokens, 12345);
    assert_eq!(
        record,
        Provenance {
            model: "claude-opus-4-8".to_string(),
            tokens: TokenUsage {
                input: 1000,
                output: 500,
                cache_read: None,
                cache_write: None,
            },
            estimated_cost_usd: Some("0.0525".to_string()),
            wall_ms: 12345,
            price_table_version: PRICE_TABLE_VERSION,
        }
    );
}

#[test]
fn unknown_provenance_field_is_malformed() {
    let mut value = json_of(&ev_gen_prov());
    value["payload"]["fields"]["provenance"]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_token_usage_field_is_malformed() {
    let mut value = json_of(&ev_gen_prov());
    value["payload"]["fields"]["provenance"]["tokens"]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn ev_gen_usage_round_trips_equal() {
    assert_eq!(
        validate_event(json_of(&ev_gen_usage())).unwrap(),
        ev_gen_usage()
    );
}

#[test]
fn ev_gen_usage_round_trips_through_the_verifier() {
    let canonical = canonical_of(&ev_gen_usage());
    let name = event_object_name(&ev_gen_usage());
    let bytes = store_hash::envelope_bytes(ObjectKind::Event, &canonical);
    let verified: VerifiedObject = store_hash::verify_object(&name, &bytes).unwrap();
    assert_eq!(verified.kind, ObjectKind::Event);
}

#[test]
fn ev_gen_usage_carries_the_usage_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen_usage())).unwrap();
    assert!(canonical.contains("\"usage\""));
}

#[test]
fn ev_gen_omits_the_empty_usage_key() {
    let canonical = String::from_utf8(canonical_of(&ev_gen())).unwrap();
    assert!(!canonical.contains("\"usage\""));
}

#[test]
fn ev_gen_usage_sorts_its_entry_keys_canonically_after_task_bundle() {
    let canonical = String::from_utf8(canonical_of(&ev_gen_usage())).unwrap();
    let expected = format!(
        "\"taskBundle\":\"{H4}\",\"usage\":[{{\"attempt\":1,\"costUsd\":\"0.0525\",\"durationMs\":12345,\"engine\":\"claude\",\"numTurns\":2,\"outcome\":\"tests-failed\",\"requestedModel\":\"sonnet\",\"resolvedModel\":\"claude-sonnet-4-5\",\"source\":\"frontmatter\",\"tokens\":{{\"input\":1000,\"output\":500}}}}"
    );
    assert!(canonical.contains(&expected));
}

#[test]
fn unknown_attempt_usage_field_is_malformed() {
    let mut value = json_of(&ev_gen_usage());
    value["payload"]["fields"]["usage"][0]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}

#[test]
fn unknown_attempt_usage_token_field_is_malformed() {
    let mut value = json_of(&ev_gen_usage());
    value["payload"]["fields"]["usage"][0]["tokens"]["bogus"] = json!(1);
    assert_malformed(validate_event(value));
}
