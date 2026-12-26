use std::path::{Path, PathBuf};

use napl_store::store_hash::{canonical_json, ObjectKind};
use napl_store::store_kinds::validate_payload;
use serde_json::Value;

const MINIMUM_PER_KIND: usize = 5;

fn fixtures() -> Vec<(String, bool, Value)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/I-11");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("the I-11 fixtures are readable")
        .map(|entry| entry.expect("an entry").path())
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let name = path
                .file_name()
                .expect("a name")
                .to_string_lossy()
                .into_owned();
            let valid = name.starts_with("valid-");
            assert!(valid || name.starts_with("invalid-"), "{name}");
            let text = std::fs::read_to_string(path).expect("readable");
            (name, valid, serde_json::from_str(&text).expect("JSON"))
        })
        .collect()
}

#[test]
fn i11_every_v5_record_kind_is_accepted_or_refused_as_its_fixture_says() {
    let found = fixtures();
    for wanted in [true, false] {
        assert!(
            found
                .iter()
                .filter(|(_, valid, _)| *valid == wanted)
                .count()
                >= MINIMUM_PER_KIND
        );
    }
    for (name, valid, fixture) in found {
        let kind = fixture["kind"]
            .as_str()
            .and_then(ObjectKind::from_wire)
            .expect("a kind");
        let verdict = validate_payload(kind, &canonical_json(&fixture["value"]));
        assert_eq!(verdict.is_ok(), valid, "{name}: {verdict:?}");
    }
}
