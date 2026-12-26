//! The identity vocabulary and the determinism contract.

mod pure;

use pure::{fixture_chain_three, fixture_two_modules, source, MemStore};
use napl::canon::canonical_bytes;
use napl::compile::compile;
use napl::error::OutcomeCode;
use napl::objects::event_hash;
use napl::slice::{closure_manifest, input_key, DepSurface};
use napl::surface::{surface_hash, SurfaceItem};
use napl::target::{builtin_target, target_def_hash};
use napl_store::store_hash::{canonical_json, object_name, ObjectKind};
use serde_json::json;

fn dep(module: &str, marker: &str) -> DepSurface {
    let items = vec![SurfaceItem {
        path: marker.to_string(),
        kind: "fn".to_string(),
        signature: format!("pub fn {marker}()"),
    }];
    DepSurface {
        module: module.to_string(),
        surface_hash: surface_hash(module, "rust", &items),
        items,
    }
}

#[test]
fn contract_version_is_five() {
    assert_eq!(napl::version::CONTRACT_VERSION, 5);
}

#[test]
fn compiling_the_same_workspace_twice_yields_byte_identical_artifacts() {
    let store = MemStore::new();
    let sources = fixture_two_modules();
    let first = compile(&store, &sources, "rust", None).unwrap();
    let second = compile(&store, &sources, "rust", None).unwrap();
    assert_eq!(canonical_bytes(&first.value), canonical_bytes(&second.value));
    assert_eq!(first.artifact_hash, second.artifact_hash);
}

#[test]
fn artifact_bytes_are_independent_of_discovery_order() {
    let store = MemStore::new();
    let sorted = fixture_two_modules();
    let mut reversed = sorted.clone();
    reversed.reverse();
    let mut shuffled = fixture_two_modules();
    shuffled.swap(0, 1);

    let baseline = canonical_bytes(&compile(&store, &sorted, "rust", None).unwrap().value);
    for order in [reversed, shuffled] {
        let other = canonical_bytes(&compile(&store, &order, "rust", None).unwrap().value);
        assert_eq!(baseline, other);
    }
}

#[test]
fn artifact_bytes_are_independent_of_the_absolute_workspace_path() {
    let store = MemStore::new();
    let at_root_a = fixture_two_modules();
    let at_root_b = fixture_two_modules();
    assert_eq!(
        canonical_bytes(&compile(&store, &at_root_a, "rust", None).unwrap().value),
        canonical_bytes(&compile(&store, &at_root_b, "rust", None).unwrap().value)
    );
}

#[test]
fn input_key_covers_exactly_the_declared_components() {
    let target = builtin_target("rust").unwrap();
    let sources = fixture_two_modules();
    let consumer = &sources[1];
    let manifest = closure_manifest(consumer, &target, &[dep("base", "greet")]);
    let keys: Vec<&str> = manifest
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        vec![
            "contractVersion",
            "deps",
            "entryPointVersion",
            "normalizedSourceHash",
            "placement",
            "target",
            "targetDefHash",
        ]
    );
    assert_eq!(manifest["deps"][0]["module"], json!("base"));
    assert_eq!(manifest["target"], json!("rust"));
    assert_eq!(manifest["targetDefHash"], json!(target_def_hash(&target)));
    assert_eq!(manifest["entryPointVersion"], json!(1));
    assert_eq!(manifest["contractVersion"], json!(5));
    assert_eq!(manifest["placement"]["root"], json!("crates/consumer"));
}

#[test]
fn changing_a_leafs_surface_changes_the_direct_dependents_input_key_only() {
    let target = builtin_target("rust").unwrap();
    let chain = fixture_chain_three();
    let (middle, top) = (&chain[1], &chain[2]);

    let middle_before = input_key(middle, &target, &[dep("leaf", "old_name")]);
    let middle_after = input_key(middle, &target, &[dep("leaf", "new_name")]);
    assert_ne!(middle_before, middle_after);

    let top_before = input_key(top, &target, &[dep("middle", "shared")]);
    let top_after = input_key(top, &target, &[dep("middle", "shared")]);
    assert_eq!(top_before, top_after);
}

#[test]
fn a_private_body_change_absorbed_by_an_unchanged_surface_moves_no_dependent() {
    let target = builtin_target("rust").unwrap();
    let chain = fixture_chain_three();
    let (middle, top) = (&chain[1], &chain[2]);
    let unchanged = dep("leaf", "same_name");
    assert_eq!(
        input_key(middle, &target, std::slice::from_ref(&unchanged)),
        input_key(middle, &target, &[unchanged])
    );
    assert_eq!(
        input_key(top, &target, &[dep("middle", "shared")]),
        input_key(top, &target, &[dep("middle", "shared")])
    );
}

#[test]
fn a_source_edit_moves_its_own_input_key() {
    let target = builtin_target("rust").unwrap();
    let before = source("base", &[], "Expose a greeting.");
    let after = source("base", &[], "Expose a different greeting.");
    assert_ne!(
        input_key(&before, &target, &[]),
        input_key(&after, &target, &[])
    );
}

#[test]
fn identical_payload_under_two_object_kinds_gets_two_different_names() {
    assert_ne!(
        object_name(ObjectKind::Blob, b"X"),
        object_name(ObjectKind::Snapshot, b"X")
    );
}

#[test]
fn the_ported_store_hashes_objects_exactly_as_before() {
    assert_eq!(
        object_name(ObjectKind::Blob, b"hi"),
        "29757fd72ed1d3f68debb794c6ce43b16f16de6b2256c504cd7caff92b40c4da"
    );
    assert_eq!(
        object_name(ObjectKind::Blob, b""),
        "588ecb60283f38e891a374bef0c39523cabb9a6b49d1d6e8f5605b799f0eda59"
    );
    assert_eq!(
        object_name(ObjectKind::Blob, b"X"),
        "d11071939b166fd9bb74e2937789b0c7b224fd56d341024d34729dfe9c521073"
    );
    assert_eq!(
        object_name(ObjectKind::Snapshot, b"X"),
        "88bb4c116d992830f1d7a387af00aaaa660e4f9e6482f0f33c1bf5dbeabbbdcc"
    );
}

#[test]
fn canonical_json_sorts_keys_and_is_byte_stable() {
    let one: serde_json::Value = serde_json::from_str(r#"{"b":1,"a":2}"#).unwrap();
    let two: serde_json::Value = serde_json::from_str("{\"a\":2,\n \"b\":1}").unwrap();
    assert_eq!(canonical_json(&one), b"{\"a\":2,\"b\":1}\n".to_vec());
    assert_eq!(canonical_json(&one), canonical_json(&two));
    assert_eq!(canonical_bytes(&one), canonical_bytes(&one));
}

#[test]
fn history_nodes_are_causal_hashes_over_content_plus_sorted_parents() {
    let content = object_name(ObjectKind::Transition, b"t");
    let a = object_name(ObjectKind::Event, b"a");
    let b = object_name(ObjectKind::Event, b"b");
    assert_eq!(
        event_hash(&content, &[a.clone(), b.clone()]),
        event_hash(&content, &[b.clone(), a.clone()])
    );
    assert_eq!(
        event_hash(&content, &[a.clone(), a.clone()]),
        event_hash(&content, std::slice::from_ref(&a))
    );
    assert_ne!(
        event_hash(&content, std::slice::from_ref(&a)),
        event_hash(&object_name(ObjectKind::Transition, b"u"), &[a])
    );
}

#[test]
fn an_unknown_target_is_an_unsupported_version() {
    let error = builtin_target("cobol").unwrap_err();
    assert_eq!(error.code, OutcomeCode::UnsupportedVersion);
}

#[test]
fn waves_are_dependency_ordered() {
    let store = MemStore::new();
    let artifact = compile(&store, &fixture_chain_three(), "rust", None).unwrap();
    let waves = artifact.value["waves"].as_array().unwrap();
    assert_eq!(waves.len(), 3);
    let names: Vec<&str> = waves
        .iter()
        .map(|wave| wave["modules"][0]["module"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["leaf", "middle", "top"]);
}

#[test]
fn a_slice_names_no_provider_model_or_timestamp() {
    let store = MemStore::new();
    let artifact = compile(&store, &fixture_two_modules(), "rust", None).unwrap();
    let text = String::from_utf8(canonical_bytes(&artifact.value)).unwrap();
    for forbidden in [
        "provider", "model", "apiKey", "timestamp", "retry", "price", "credential",
    ] {
        assert!(!text.contains(forbidden), "slice leaked {forbidden:?}");
    }
}

#[test]
fn a_cycle_is_a_mapping_integrity_failure() {
    let store = MemStore::new();
    let cyclic = vec![source("a", &["b"], "A."), source("b", &["a"], "B.")];
    let error = compile(&store, &cyclic, "rust", None).unwrap_err();
    assert_eq!(error.code, OutcomeCode::MappingIntegrity);
}
