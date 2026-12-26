use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;

use super::*;

const BLOB1_PAYLOAD: &[u8] = b"The greeting module.\n";
const BLOB1_ENVELOPE: &[u8] = b"napl-store blob v1 21\nThe greeting module.\n";
const BLOB1_NAME: &str = "0965493c60ab6b118535fc59c5a793c753295acd9fd8d75e084288459624fe93";

const BLOB2_PAYLOAD: &[u8] = b"other\n";
const BLOB2_NAME: &str = "ee9b438b4cf07aa2fd3296dcef33b8c72f6c78bd2571ef9f430a4813f080b98d";

const SNAP0_PAYLOAD: &[u8] =
    b"{\"parents\":[\"9999999999999999999999999999999999999999999999999999999999999999\"],\"root\":{},\"seq\":0}\n";
const SNAP0_ENVELOPE: &[u8] =
    b"napl-store snapshot v1 99\n{\"parents\":[\"9999999999999999999999999999999999999999999999999999999999999999\"],\"root\":{},\"seq\":0}\n";
const SNAP0_NAME: &str = "b7281259c1fa6f5b9fa3b295d6ee09705ddb02a3387bdd111888d697b63a4242";

const SNAP1_PAYLOAD: &[u8] =
    b"{\"parents\":[\"b7281259c1fa6f5b9fa3b295d6ee09705ddb02a3387bdd111888d697b63a4242\"],\"root\":{},\"seq\":1}\n";
const SNAP1_NAME: &str = "289f591aec3ebd915526648ad486d6b028dca5200e9c392b7fdaf4c498f6ec09";

const ZERO_NAME: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const ONES_NAME: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const TWOS_NAME: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const THREES_NAME: &str = "3333333333333333333333333333333333333333333333333333333333333333";
const FOURS_NAME: &str = "4444444444444444444444444444444444444444444444444444444444444444";

const CORRUPT_TREE_PAYLOAD: &[u8] = b"corrupt\n";

const OWNER_TOKEN: &str = "tok-aaaa";
const OTHER_OWNER_TOKEN: &str = "tok-bbbb";
const THIS_HOST: &str = "this-host";
const OTHER_HOST: &str = "other-host";
const STALE_PID: u64 = 424242;

const COMMIT_M_BYTES: &[u8] = b"{\"domain\":\"greeting\",\"owner\":\"tok-aaaa\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[{\"hash\":\"2222222222222222222222222222222222222222222222222222222222222222\",\"mode\":33188,\"op\":\"writeFile\",\"path\":\"greeting/src/lib.rs\"}]}\n";

const COMMIT_M2_BYTES: &[u8] = b"{\"domain\":\"greeting\",\"owner\":\"tok-bbbb\",\"snapshot\":\"1111111111111111111111111111111111111111111111111111111111111111\",\"steps\":[]}\n";

const ATTEMPT_M_BYTES: &[u8] = b"{\"attemptId\":\"att-0001\",\"diagnostics\":[],\"module\":\"greeting\",\"operation\":\"agent-run\",\"state\":\"inFlight\",\"target\":\"rust\"}\n";

fn dead(_pid: u64) -> bool {
    false
}

struct MemoryProvider {
    objects: BTreeMap<String, Vec<u8>>,
    head: Option<String>,
}

impl ObjectProvider for MemoryProvider {
    fn object_bytes(&self, hash: &str) -> Option<Vec<u8>> {
        self.objects.get(hash).cloned()
    }

    fn head_snapshot_hash(&self) -> Option<String> {
        self.head.clone()
    }
}

fn commit_marker() -> store_txn_core::CommitMarker {
    store_txn_core::CommitMarker {
        domain: "greeting".to_string(),
        owner: OWNER_TOKEN.to_string(),
        snapshot: ONES_NAME.to_string(),
        steps: vec![store_txn_core::InstallStep::WriteFile {
            path: "greeting/src/lib.rs".to_string(),
            hash: TWOS_NAME.to_string(),
            mode: 33188,
        }],
    }
}

fn other_commit_marker() -> store_txn_core::CommitMarker {
    store_txn_core::CommitMarker {
        domain: "greeting".to_string(),
        owner: OTHER_OWNER_TOKEN.to_string(),
        snapshot: ONES_NAME.to_string(),
        steps: Vec::new(),
    }
}

fn attempt_marker() -> store_txn_core::AttemptMarker {
    store_txn_core::AttemptMarker {
        attempt_id: "att-0001".to_string(),
        diagnostics: Vec::new(),
        module: "greeting".to_string(),
        operation: "agent-run".to_string(),
        state: store_txn_core::AttemptState::InFlight,
        target: Some("rust".to_string()),
    }
}

fn temp_store() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary store root")
}

fn put_object(root: &Path, name: &str, bytes: &[u8]) {
    let path = object_path(root, name);
    fs::create_dir_all(path.parent().expect("a fan-out directory")).expect("the fan-out directory");
    fs::write(path, bytes).expect("the object file");
}

fn put_blob1(root: &Path) {
    put_object(root, BLOB1_NAME, BLOB1_ENVELOPE);
}

fn put_snapshot(root: &Path, name: &str, payload: &[u8]) {
    put_object(
        root,
        name,
        &store_hash::envelope_bytes(store_hash::ObjectKind::Snapshot, payload),
    );
}

fn put_head(root: &Path, snapshot: &str) {
    fs::write(root.join(HEAD_FILE), format!("{snapshot}\n")).expect("the HEAD file");
}

fn put_installed(root: &Path, snapshot: &str) {
    fs::write(root.join(INSTALLED_FILE), format!("{snapshot}\n")).expect("the INSTALLED stamp");
}

fn lock_bytes(name: &str, host: &str) -> Vec<u8> {
    store_txn_core::canonical_lock(&store_txn_core::LockFile {
        host: host.to_string(),
        pid: STALE_PID,
        purpose: name.to_string(),
        start_time: 0,
        token: name.to_string(),
    })
}

fn put_lock(root: &Path, name: &str, host: &str) {
    let dir = root.join(LOCKS_DIR);
    fs::create_dir_all(&dir).expect("the locks directory");
    fs::write(dir.join(format!("{name}.lock")), lock_bytes(name, host)).expect("the lock file");
}

fn put_module_state(root: &Path, generated_tree: &str) -> String {
    let state = store_objects::ModuleState {
        prompt_blob: ZERO_NAME.to_string(),
        block_index: ONES_NAME.to_string(),
        mapl: None,
        ir: None,
        targets: BTreeMap::from([(
            "rust".to_string(),
            store_objects::TargetArtifacts {
                generated_tree: generated_tree.to_string(),
                attribution: None,
            },
        )]),
    };
    let payload =
        store_hash::canonical_json(&serde_json::to_value(&state).expect("a module state value"));
    let name = store_objects::module_state_object_name(&state);
    put_object(
        root,
        &name,
        &store_hash::envelope_bytes(store_hash::ObjectKind::ModuleState, &payload),
    );
    name
}

fn put_greeting_snapshot(root: &Path, module_state: &str) -> String {
    let snapshot = store_objects::Snapshot {
        parents: vec![SNAP0_NAME.to_string()],
        seq: 1,
        root: BTreeMap::from([(
            "greeting".to_string(),
            store_objects::RootEntry {
                module_state: module_state.to_string(),
                event_head: TWOS_NAME.to_string(),
            },
        )]),
    };
    let payload =
        store_hash::canonical_json(&serde_json::to_value(&snapshot).expect("a snapshot value"));
    let name = store_objects::snapshot_object_name(&snapshot);
    put_object(
        root,
        &name,
        &store_hash::envelope_bytes(store_hash::ObjectKind::Snapshot, &payload),
    );
    name
}

fn put_two_file_tree(root: &Path, b_hash: &str) -> String {
    let tree = store_tree::Tree {
        entries: vec![
            store_tree::TreeEntry {
                name: "a.rs".to_string(),
                kind: store_tree::EntryKind::File,
                hash: BLOB1_NAME.to_string(),
                mode: 33188,
            },
            store_tree::TreeEntry {
                name: "b.rs".to_string(),
                kind: store_tree::EntryKind::File,
                hash: b_hash.to_string(),
                mode: 33188,
            },
        ],
    };
    let payload = store_hash::canonical_json(&serde_json::to_value(&tree).expect("a tree value"));
    let name = store_tree::tree_object_name(&tree);
    put_object(
        root,
        &name,
        &store_hash::envelope_bytes(store_hash::ObjectKind::Tree, &payload),
    );
    name
}

fn put_payload_preflight_store(root: &Path, b_hash: &str) {
    put_blob1(root);
    let tree = put_two_file_tree(root, b_hash);
    let module_state = put_module_state(root, &tree);
    let snapshot = put_greeting_snapshot(root, &module_state);
    put_head(root, &snapshot);
}

fn live_tree_file_count(live: &Path) -> usize {
    fs::read_dir(live).expect("the live tree").count()
}

fn read_bytes(path: &Path) -> Vec<u8> {
    fs::read(path).expect("an existing file")
}

#[test]
fn read_blob_returns_its_envelope_bytes() {
    let store = temp_store();
    put_blob1(store.path());

    let provider = DiskProvider::open(store.path());

    assert_eq!(
        provider.object_bytes(BLOB1_NAME),
        Some(BLOB1_ENVELOPE.to_vec())
    );
}

#[test]
fn read_snapshot_returns_its_envelope_bytes() {
    let store = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);

    let provider = DiskProvider::open(store.path());

    assert_eq!(
        provider.object_bytes(SNAP0_NAME),
        Some(SNAP0_ENVELOPE.to_vec())
    );
}

#[test]
fn read_absent_name_returns_none() {
    let store = temp_store();
    put_blob1(store.path());

    let provider = DiskProvider::open(store.path());

    assert_eq!(provider.object_bytes(ZERO_NAME), None);
}

#[test]
fn read_head_present_returns_the_hash_without_its_newline() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    let provider = DiskProvider::open(store.path());

    assert_eq!(provider.head_snapshot_hash(), Some(SNAP0_NAME.to_string()));
}

#[test]
fn read_head_absent_returns_none() {
    let store = temp_store();

    let provider = DiskProvider::open(store.path());

    assert_eq!(provider.head_snapshot_hash(), None);
}

#[test]
fn disk_and_memory_providers_agree_on_every_query() {
    let store = temp_store();
    put_blob1(store.path());
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_head(store.path(), SNAP0_NAME);

    let disk = DiskProvider::open(store.path());
    let memory = MemoryProvider {
        objects: BTreeMap::from([
            (BLOB1_NAME.to_string(), BLOB1_ENVELOPE.to_vec()),
            (SNAP0_NAME.to_string(), SNAP0_ENVELOPE.to_vec()),
        ]),
        head: Some(SNAP0_NAME.to_string()),
    };

    assert_eq!(
        disk.object_bytes(BLOB1_NAME),
        memory.object_bytes(BLOB1_NAME)
    );
    assert_eq!(
        disk.object_bytes(SNAP0_NAME),
        memory.object_bytes(SNAP0_NAME)
    );
    assert_eq!(disk.object_bytes(ZERO_NAME), memory.object_bytes(ZERO_NAME));
    assert_eq!(disk.head_snapshot_hash(), memory.head_snapshot_hash());
}

#[test]
fn publishing_a_new_object_returns_its_name() {
    let store = temp_store();

    let name = publish_object(
        store.path(),
        store_hash::ObjectKind::Blob,
        BLOB1_PAYLOAD,
        OWNER_TOKEN,
    )
    .expect("the publication succeeds");

    assert_eq!(name, BLOB1_NAME);
}

#[test]
fn publishing_a_new_object_stores_its_envelope_bytes() {
    let store = temp_store();

    publish_object(
        store.path(),
        store_hash::ObjectKind::Blob,
        BLOB1_PAYLOAD,
        OWNER_TOKEN,
    )
    .expect("the publication succeeds");

    assert_eq!(
        read_bytes(&object_path(store.path(), BLOB1_NAME)),
        BLOB1_ENVELOPE.to_vec()
    );
}

#[test]
fn republishing_an_existing_object_is_an_idempotent_success() {
    let store = temp_store();
    put_blob1(store.path());

    let name = publish_object(
        store.path(),
        store_hash::ObjectKind::Blob,
        BLOB1_PAYLOAD,
        OWNER_TOKEN,
    )
    .expect("the publication succeeds");

    assert_eq!(name, BLOB1_NAME);
    assert_eq!(
        read_bytes(&object_path(store.path(), BLOB1_NAME)),
        BLOB1_ENVELOPE.to_vec()
    );
}

#[test]
fn publishing_over_mismatched_bytes_is_an_integrity_failure() {
    let store = temp_store();
    let blob2_envelope = store_hash::envelope_bytes(store_hash::ObjectKind::Blob, BLOB2_PAYLOAD);
    assert_eq!(
        store_hash::object_name(store_hash::ObjectKind::Blob, BLOB2_PAYLOAD),
        BLOB2_NAME
    );
    put_object(store.path(), BLOB1_NAME, &blob2_envelope);

    let error = publish_object(
        store.path(),
        store_hash::ObjectKind::Blob,
        BLOB1_PAYLOAD,
        OWNER_TOKEN,
    )
    .expect_err("the publication fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, BLOB1_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert_eq!(
        read_bytes(&object_path(store.path(), BLOB1_NAME)),
        blob2_envelope
    );
}

#[test]
fn writing_head_stores_the_hash_and_one_newline() {
    let store = temp_store();

    write_head(store.path(), SNAP0_NAME).expect("the HEAD write succeeds");

    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP0_NAME}\n").into_bytes()
    );
}

#[test]
fn a_matching_compare_and_set_moves_head_forward() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    compare_and_set_head(store.path(), Some(SNAP0_NAME), SNAP1_NAME)
        .expect("the compare-and-set succeeds");

    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP1_NAME}\n").into_bytes()
    );
}

#[test]
fn a_conflicting_compare_and_set_returns_head_conflict() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    let error = compare_and_set_head(store.path(), Some(ZERO_NAME), SNAP1_NAME)
        .expect_err("the compare-and-set fails");

    match error {
        StoreIoError::HeadConflict { expected, found } => {
            assert_eq!(expected, Some(ZERO_NAME.to_string()));
            assert_eq!(found, Some(SNAP0_NAME.to_string()));
        }
        other => panic!("expected a head conflict, got {other:?}"),
    }
}

#[test]
fn a_conflicting_compare_and_set_leaves_head_unchanged() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    let _ = compare_and_set_head(store.path(), Some(ZERO_NAME), SNAP1_NAME);

    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP0_NAME}\n").into_bytes()
    );
}

#[test]
fn a_commit_marker_holds_its_canonical_bytes() {
    let store = temp_store();

    write_commit_marker(store.path(), &commit_marker()).expect("the marker write succeeds");

    assert_eq!(
        read_bytes(&store.path().join(format!("{MARKERS_DIR}/{ONES_NAME}.json"))),
        COMMIT_M_BYTES.to_vec()
    );
}

#[test]
fn a_commit_marker_is_keyed_by_its_snapshot_path() {
    let store = temp_store();

    write_commit_marker(store.path(), &commit_marker()).expect("the marker write succeeds");

    assert!(store
        .path()
        .join("markers/1111111111111111111111111111111111111111111111111111111111111111.json")
        .exists());
}

#[test]
fn an_attempt_marker_holds_its_canonical_bytes() {
    let store = temp_store();

    write_attempt_marker(store.path(), OWNER_TOKEN, &attempt_marker())
        .expect("the marker write succeeds");

    assert_eq!(
        read_bytes(
            &store
                .path()
                .join(format!("{ATTEMPTS_DIR}/{OWNER_TOKEN}.json"))
        ),
        ATTEMPT_M_BYTES.to_vec()
    );
}

#[test]
fn an_attempt_marker_is_keyed_by_its_owner_token_path() {
    let store = temp_store();

    write_attempt_marker(store.path(), OWNER_TOKEN, &attempt_marker())
        .expect("the marker write succeeds");

    assert!(store.path().join("attempts/tok-aaaa.json").exists());
}

#[test]
fn installing_to_head_stamps_the_installed_snapshot() {
    let store = temp_store();
    let live = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_head(store.path(), SNAP0_NAME);

    install_to_head(store.path(), live.path()).expect("the install succeeds");

    assert_eq!(
        read_bytes(&store.path().join(INSTALLED_FILE)),
        format!("{SNAP0_NAME}\n").into_bytes()
    );
}

#[test]
fn recovering_an_ancestor_marker_deletes_it() {
    let store = temp_store();
    let live = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP1_NAME);
    put_installed(store.path(), SNAP0_NAME);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: SNAP0_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    recover(store.path(), live.path(), THIS_HOST, &dead).expect("recovery succeeds");

    assert!(!store
        .path()
        .join(format!("{MARKERS_DIR}/{SNAP0_NAME}.json"))
        .exists());
}

#[test]
fn recovering_an_ancestor_marker_advances_the_installed_stamp() {
    let store = temp_store();
    let live = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP1_NAME);
    put_installed(store.path(), SNAP0_NAME);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: SNAP0_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    recover(store.path(), live.path(), THIS_HOST, &dead).expect("recovery succeeds");

    assert_eq!(
        read_bytes(&store.path().join(INSTALLED_FILE)),
        format!("{SNAP1_NAME}\n").into_bytes()
    );
}

#[test]
fn recovering_a_foreign_owned_marker_leaves_it_in_place() {
    let store = temp_store();
    let live = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP0_NAME);
    put_lock(store.path(), OWNER_TOKEN, OTHER_HOST);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: SNAP1_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    recover(store.path(), live.path(), THIS_HOST, &dead).expect("recovery succeeds");

    assert!(store
        .path()
        .join(format!("{MARKERS_DIR}/{SNAP1_NAME}.json"))
        .exists());
}

#[test]
fn the_janitor_clears_the_staging_scratch() {
    let store = temp_store();
    let tmp = store.path().join(TMP_DIR);
    fs::create_dir_all(&tmp).expect("the tmp directory");
    fs::write(tmp.join("scratch"), b"litter").expect("the scratch entry");

    janitor(store.path(), THIS_HOST, &dead).expect("the janitor succeeds");

    assert_eq!(fs::read_dir(&tmp).expect("the tmp directory").count(), 0);
}

#[test]
fn a_staged_payload_is_a_distinct_inode_from_its_store_object() {
    let store = temp_store();
    let staging = temp_store();
    put_blob1(store.path());

    let staged = stage_object_payload(store.path(), staging.path(), BLOB1_NAME)
        .expect("the staging succeeds");

    let staged_inode = fs::metadata(&staged).expect("the staged file").ino();
    let object_inode = fs::metadata(object_path(store.path(), BLOB1_NAME))
        .expect("the store object")
        .ino();
    assert_ne!(staged_inode, object_inode);
    assert_eq!(read_bytes(&staged), BLOB1_PAYLOAD.to_vec());
}

#[test]
fn a_compare_and_set_holds_the_head_lock_across_its_critical_section() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    let mut locked_during = false;
    compare_and_set_head_observed(store.path(), Some(SNAP0_NAME), SNAP1_NAME, &mut |root| {
        locked_during = root.join("locks/HEAD.lock").exists();
    })
    .expect("the compare-and-set succeeds");

    assert!(locked_during);
    assert!(!store.path().join("locks/HEAD.lock").exists());
    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP1_NAME}\n").into_bytes()
    );
}

#[test]
fn the_second_serialized_compare_and_set_loses_under_the_head_lock() {
    let store = temp_store();
    put_head(store.path(), SNAP0_NAME);

    compare_and_set_head(store.path(), Some(SNAP0_NAME), SNAP1_NAME)
        .expect("the first compare-and-set succeeds");
    let error = compare_and_set_head(store.path(), Some(SNAP0_NAME), SNAP1_NAME)
        .expect_err("the second compare-and-set fails");

    match error {
        StoreIoError::HeadConflict { expected, found } => {
            assert_eq!(expected, Some(SNAP0_NAME.to_string()));
            assert_eq!(found, Some(SNAP1_NAME.to_string()));
        }
        other => panic!("expected a head conflict, got {other:?}"),
    }
    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP1_NAME}\n").into_bytes()
    );
    assert!(!store.path().join("locks/HEAD.lock").exists());
}

#[test]
fn a_stale_lock_is_stolen_aside_under_the_janitor_lock() {
    let store = temp_store();
    put_lock(store.path(), "greeting", THIS_HOST);

    let guard =
        acquire_lock(store.path(), "greeting", THIS_HOST, &dead).expect("the stale lock is stolen");

    assert!(store.path().join("locks/greeting.lock.stolen").exists());
    assert!(store.path().join("locks/greeting.lock").exists());
    release_lock(guard).expect("the release succeeds");
}

#[test]
fn a_dead_janitor_lock_is_reaped_and_no_longer_blocks_stealing_a_stale_lock() {
    let store = temp_store();
    put_lock(store.path(), "greeting", THIS_HOST);
    put_lock(store.path(), JANITOR_LOCK, THIS_HOST);

    let guard =
        acquire_lock(store.path(), "greeting", THIS_HOST, &dead).expect("the stale lock is stolen");

    assert!(store.path().join("locks/greeting.lock.stolen").exists());
    assert!(!store.path().join("locks/janitor.lock").exists());
    release_lock(guard).expect("the release succeeds");
}

#[test]
fn a_steal_is_refused_when_the_janitor_lock_cannot_be_taken() {
    let store = temp_store();
    put_lock(store.path(), "greeting", THIS_HOST);
    put_lock(store.path(), JANITOR_LOCK, OTHER_HOST);

    let error = acquire_lock(store.path(), "greeting", THIS_HOST, &dead)
        .expect_err("the acquisition fails");

    assert!(!store.path().join("locks/greeting.lock.stolen").exists());
    assert_eq!(
        read_bytes(&store.path().join("locks/greeting.lock")),
        lock_bytes("greeting", THIS_HOST)
    );
    match error {
        StoreIoError::Io(_) => {}
        other => panic!("expected an io failure, got {other:?}"),
    }
}

#[test]
fn republishing_an_identical_commit_marker_is_an_idempotent_success() {
    let store = temp_store();
    write_commit_marker(store.path(), &commit_marker()).expect("the marker write succeeds");

    write_commit_marker(store.path(), &commit_marker()).expect("the rewrite succeeds");

    assert_eq!(
        read_bytes(&store.path().join(format!("{MARKERS_DIR}/{ONES_NAME}.json"))),
        COMMIT_M_BYTES.to_vec()
    );
}

#[test]
fn a_conflicting_commit_marker_is_an_integrity_failure_that_replaces_nothing() {
    let store = temp_store();
    write_commit_marker(store.path(), &commit_marker()).expect("the marker write succeeds");
    assert_eq!(
        store_txn_core::canonical_commit_marker(&other_commit_marker()),
        COMMIT_M2_BYTES.to_vec()
    );

    let error = write_commit_marker(store.path(), &other_commit_marker())
        .expect_err("the marker write fails");

    match error {
        StoreIoError::Integrity(snapshot) => assert_eq!(snapshot, ONES_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert_eq!(
        read_bytes(&store.path().join(format!("{MARKERS_DIR}/{ONES_NAME}.json"))),
        COMMIT_M_BYTES.to_vec()
    );
}

#[test]
fn installing_over_a_missing_module_state_aborts_before_any_step() {
    let store = temp_store();
    let live = temp_store();
    let snapshot = put_greeting_snapshot(store.path(), FOURS_NAME);
    put_head(store.path(), &snapshot);

    let error = install_to_head(store.path(), live.path()).expect_err("the install fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, FOURS_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!store.path().join(INSTALLED_FILE).exists());
    assert_eq!(live_tree_file_count(live.path()), 0);
}

#[test]
fn installing_over_a_corrupt_generated_tree_aborts_before_any_step() {
    let store = temp_store();
    let live = temp_store();
    let module_state = put_module_state(store.path(), FOURS_NAME);
    put_object(
        store.path(),
        FOURS_NAME,
        &store_hash::envelope_bytes(store_hash::ObjectKind::Tree, CORRUPT_TREE_PAYLOAD),
    );
    let snapshot = put_greeting_snapshot(store.path(), &module_state);
    put_head(store.path(), &snapshot);

    let error = install_to_head(store.path(), live.path()).expect_err("the install fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, FOURS_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!store.path().join(INSTALLED_FILE).exists());
    assert_eq!(live_tree_file_count(live.path()), 0);
}

#[test]
fn installing_over_an_absent_payload_aborts_before_the_earlier_healthy_payload() {
    let store = temp_store();
    let live = temp_store();
    put_payload_preflight_store(store.path(), BLOB2_NAME);

    let error = install_to_head(store.path(), live.path()).expect_err("the install fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, BLOB2_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!store.path().join(INSTALLED_FILE).exists());
    assert_eq!(live_tree_file_count(live.path()), 0);
}

#[test]
fn installing_over_a_corrupt_payload_aborts_before_the_earlier_healthy_payload() {
    let store = temp_store();
    let live = temp_store();
    put_payload_preflight_store(store.path(), FOURS_NAME);
    put_object(
        store.path(),
        FOURS_NAME,
        &store_hash::envelope_bytes(store_hash::ObjectKind::Blob, BLOB2_PAYLOAD),
    );

    let error = install_to_head(store.path(), live.path()).expect_err("the install fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, FOURS_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!store.path().join(INSTALLED_FILE).exists());
    assert_eq!(live_tree_file_count(live.path()), 0);
}

#[test]
fn installing_over_a_wrong_kind_payload_aborts_before_the_earlier_healthy_payload() {
    let store = temp_store();
    let live = temp_store();
    put_payload_preflight_store(store.path(), SNAP0_NAME);
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);

    let error = install_to_head(store.path(), live.path()).expect_err("the install fails");

    match error {
        StoreIoError::Integrity(name) => assert_eq!(name, SNAP0_NAME),
        other => panic!("expected an integrity failure, got {other:?}"),
    }
    assert!(!store.path().join(INSTALLED_FILE).exists());
    assert_eq!(live_tree_file_count(live.path()), 0);
}

#[test]
fn recovering_a_marker_keyed_by_an_unpublished_snapshot_walks_to_the_genesis_parent() {
    let store = temp_store();
    let live = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP1_NAME);
    put_lock(store.path(), OWNER_TOKEN, OTHER_HOST);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: THREES_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    recover(store.path(), live.path(), THIS_HOST, &dead).expect("recovery succeeds");

    assert!(store
        .path()
        .join(format!("{MARKERS_DIR}/{THREES_NAME}.json"))
        .exists());
    assert_eq!(
        read_bytes(&store.path().join(HEAD_FILE)),
        format!("{SNAP1_NAME}\n").into_bytes()
    );
    assert!(!store.path().join(INSTALLED_FILE).exists());
}

#[test]
fn the_janitor_collects_a_dead_local_owners_non_ancestor_marker() {
    let store = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP0_NAME);
    put_lock(store.path(), OWNER_TOKEN, THIS_HOST);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: SNAP1_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    janitor(store.path(), THIS_HOST, &dead).expect("the janitor succeeds");

    assert!(!store
        .path()
        .join(format!("{MARKERS_DIR}/{SNAP1_NAME}.json"))
        .exists());
}

#[test]
fn the_janitor_leaves_a_foreign_host_owners_non_ancestor_marker() {
    let store = temp_store();
    put_snapshot(store.path(), SNAP0_NAME, SNAP0_PAYLOAD);
    put_snapshot(store.path(), SNAP1_NAME, SNAP1_PAYLOAD);
    put_head(store.path(), SNAP0_NAME);
    put_lock(store.path(), OWNER_TOKEN, OTHER_HOST);
    write_commit_marker(
        store.path(),
        &store_txn_core::CommitMarker {
            domain: "greeting".to_string(),
            owner: OWNER_TOKEN.to_string(),
            snapshot: SNAP1_NAME.to_string(),
            steps: Vec::new(),
        },
    )
    .expect("the marker write succeeds");

    janitor(store.path(), THIS_HOST, &dead).expect("the janitor succeeds");

    assert!(store
        .path()
        .join(format!("{MARKERS_DIR}/{SNAP1_NAME}.json"))
        .exists());
}

fn alive(_pid: u64) -> bool {
    true
}

fn put_attempt(root: &Path, owner_token: &str, bytes: &[u8]) {
    let dir = root.join(ATTEMPTS_DIR);
    fs::create_dir_all(&dir).expect("the attempts directory");
    fs::write(dir.join(format!("{owner_token}.json")), bytes).expect("the attempt marker file");
}

fn put_malformed_lock(root: &Path, name: &str) {
    let dir = root.join(LOCKS_DIR);
    fs::create_dir_all(&dir).expect("the locks directory");
    fs::write(dir.join(format!("{name}.lock")), b"not a lock").expect("the lock file");
}

#[test]
fn surfacing_a_dead_local_owners_attempt_marker_carries_the_record_and_a_dead_verdict() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_lock(store.path(), OWNER_TOKEN, THIS_HOST);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 1);
    assert_eq!(surfaced[0].owner_token, OWNER_TOKEN);
    assert_eq!(surfaced[0].marker, attempt_marker());
    assert_eq!(surfaced[0].marker.attempt_id, "att-0001");
    assert!(!surfaced[0].owner_live);
}

#[test]
fn surfacing_a_live_local_owners_attempt_marker_is_a_live_verdict() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_lock(store.path(), OWNER_TOKEN, THIS_HOST);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &alive).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 1);
    assert!(surfaced[0].owner_live);
}

#[test]
fn surfacing_a_foreign_host_owners_attempt_marker_is_a_live_verdict() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_lock(store.path(), OWNER_TOKEN, OTHER_HOST);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 1);
    assert!(surfaced[0].owner_live);
}

#[test]
fn surfacing_an_attempt_marker_with_no_owner_lock_is_a_dead_verdict() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 1);
    assert!(!surfaced[0].owner_live);
}

#[test]
fn surfacing_an_attempt_marker_with_a_malformed_owner_lock_is_a_live_verdict() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_malformed_lock(store.path(), OWNER_TOKEN);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 1);
    assert!(surfaced[0].owner_live);
}

#[test]
fn surfacing_a_store_with_no_attempts_directory_returns_an_empty_list() {
    let store = temp_store();

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert!(surfaced.is_empty());
}

#[test]
fn surfacing_two_attempt_markers_orders_them_by_ascending_owner_token() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_attempt(store.path(), OTHER_OWNER_TOKEN, ATTEMPT_M_BYTES);
    put_lock(store.path(), OWNER_TOKEN, THIS_HOST);
    put_lock(store.path(), OTHER_OWNER_TOKEN, THIS_HOST);

    let surfaced =
        surface_attempt_markers(store.path(), THIS_HOST, &dead).expect("the surfacing succeeds");

    assert_eq!(surfaced.len(), 2);
    assert_eq!(surfaced[0].owner_token, OWNER_TOKEN);
    assert_eq!(surfaced[1].owner_token, OTHER_OWNER_TOKEN);
}

#[test]
fn surfacing_an_unparseable_attempt_marker_is_a_corrupt_failure_naming_its_owner_token() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, b"not a marker");

    let outcome = surface_attempt_markers(store.path(), THIS_HOST, &dead);

    match outcome {
        Err(StoreIoError::Corrupt(token)) => assert_eq!(token, OWNER_TOKEN),
        other => panic!("expected a corrupt failure, found {other:?}"),
    }
}

#[test]
fn deleting_a_present_attempt_marker_removes_its_file() {
    let store = temp_store();
    put_attempt(store.path(), OWNER_TOKEN, ATTEMPT_M_BYTES);

    delete_attempt_marker(store.path(), OWNER_TOKEN).expect("the delete succeeds");

    assert!(!store
        .path()
        .join(format!("{ATTEMPTS_DIR}/{OWNER_TOKEN}.json"))
        .exists());
}

#[test]
fn deleting_an_absent_attempt_marker_is_an_idempotent_success() {
    let store = temp_store();

    delete_attempt_marker(store.path(), OWNER_TOKEN).expect("the delete succeeds");

    assert!(!store
        .path()
        .join(format!("{ATTEMPTS_DIR}/{OWNER_TOKEN}.json"))
        .exists());
}

#[test]
fn deleting_a_present_commit_marker_removes_its_file() {
    let store = temp_store();
    write_commit_marker(store.path(), &commit_marker()).expect("the marker write succeeds");

    delete_commit_marker(store.path(), ONES_NAME).expect("the delete succeeds");

    assert!(!store
        .path()
        .join(format!("{MARKERS_DIR}/{ONES_NAME}.json"))
        .exists());
}

#[test]
fn deleting_an_absent_commit_marker_is_an_idempotent_success() {
    let store = temp_store();

    delete_commit_marker(store.path(), ONES_NAME).expect("the delete succeeds");

    assert!(!store
        .path()
        .join(format!("{MARKERS_DIR}/{ONES_NAME}.json"))
        .exists());
}

#[test]
fn an_io_error_renders_its_display_line() {
    assert_eq!(
        StoreIoError::Io("disk full".to_string()).to_string(),
        "store filesystem error: disk full"
    );
}

#[test]
fn an_integrity_error_renders_its_display_line() {
    assert_eq!(
        StoreIoError::Integrity("abc".to_string()).to_string(),
        "store object failed its integrity check: abc"
    );
}

#[test]
fn a_corrupt_error_renders_its_display_line() {
    assert_eq!(
        StoreIoError::Corrupt("tok-aaaa".to_string()).to_string(),
        "corrupt store marker: tok-aaaa"
    );
}

#[test]
fn a_head_conflict_error_renders_its_display_line() {
    assert_eq!(
        StoreIoError::HeadConflict {
            expected: Some("aaa".to_string()),
            found: Some("bbb".to_string()),
        }
        .to_string(),
        "head compare-and-set conflict: expected aaa, found bbb"
    );
    assert_eq!(
        StoreIoError::HeadConflict {
            expected: None,
            found: None,
        }
        .to_string(),
        "head compare-and-set conflict: expected none, found none"
    );
}
