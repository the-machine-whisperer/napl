#![cfg(feature = "proto-packs")]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use napl_store::store_hash::{envelope_bytes, ObjectKind};
use napl_store::store_io::{pack_names, publish_object, read_object, repack, verify_packs};
use napl_store::store_pack::{gc, SHIPPED_BASE};
use sha2::{Digest, Sha256};

const TRANSITIONS: usize = 1000;

struct Scratch {
    root: PathBuf,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn scratch(label: &str) -> Scratch {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("pack-rename-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch is creatable");
    Scratch { root }
}

fn pack_file(root: &Path, name: &str) -> PathBuf {
    root.join("objects")
        .join("pack")
        .join(format!("pack-{name}.naplpack"))
}

fn digest(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("the pack file is readable");
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn transition(
    root: &Path,
    step: usize,
    reachable: &mut BTreeSet<String>,
    envelopes: &mut BTreeMap<String, Vec<u8>>,
) {
    let payloads = [
        format!("module m{:03} prompt at step {step}\n", step % 7),
        format!("generated code of step {step}\n{}\n", "x".repeat(step % 97)),
        format!("{{\"step\":{step}}}"),
    ];
    for (offset, payload) in payloads.iter().enumerate() {
        let name = publish_object(
            root,
            ObjectKind::Blob,
            payload.as_bytes(),
            &format!("tok-{step}-{offset}"),
        )
        .expect("publication succeeds");
        envelopes.insert(
            name.clone(),
            envelope_bytes(ObjectKind::Blob, payload.as_bytes()),
        );
        reachable.insert(name);
    }
    if step.is_multiple_of(10) {
        publish_object(
            root,
            ObjectKind::Blob,
            format!("abandoned {step}").as_bytes(),
            "tok-litter",
        )
        .expect("publication succeeds");
    }
}

#[test]
fn a_thousand_transitions_without_gc_never_rewrite_or_rename_an_existing_pack() {
    let store = scratch("no-gc");
    let root = store.root.as_path();
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut envelopes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for step in 1..=TRANSITIONS {
        transition(root, step, &mut reachable, &mut envelopes);
        let outcome =
            repack(root, &reachable, &format!("tok-repack-{step}")).expect("the repack succeeds");
        let written = outcome.pack.expect("every transition writes one new pack");
        let now: BTreeSet<String> = pack_names(root).unwrap().into_iter().collect();
        let before: BTreeSet<String> = seen.keys().cloned().collect();
        assert!(
            before.is_subset(&now),
            "step {step}: a pre-existing pack path disappeared"
        );
        let added: Vec<&String> = now.difference(&before).collect();
        assert_eq!(
            added,
            vec![&written],
            "step {step}: exactly the one new pack path appears"
        );
        for (pack, sha) in &seen {
            assert_eq!(
                &digest(&pack_file(root, pack)),
                sha,
                "step {step}: pack {pack} was rewritten"
            );
        }
        let sha = digest(&pack_file(root, &written));
        assert_eq!(
            sha, written,
            "step {step}: the new pack is named by its own bytes"
        );
        seen.insert(written, sha);
    }
    assert_eq!(seen.len(), TRANSITIONS);
    for (name, envelope) in &envelopes {
        assert_eq!(
            read_object(root, name).unwrap().as_ref(),
            Some(envelope),
            "object {name}"
        );
    }
    assert!(verify_packs(root).unwrap().is_empty());
}

#[test]
fn a_scheduled_gc_rewrites_only_the_packs_it_rolls_and_loses_no_reachable_object() {
    let store = scratch("gc");
    let root = store.root.as_path();
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut envelopes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for step in 1..=250 {
        transition(root, step, &mut reachable, &mut envelopes);
        repack(root, &reachable, &format!("tok-repack-{step}")).unwrap();
        if step % 100 != 0 {
            continue;
        }
        let before: BTreeMap<String, String> = pack_names(root)
            .unwrap()
            .into_iter()
            .map(|pack| {
                let sha = digest(&pack_file(root, &pack));
                (pack, sha)
            })
            .collect();
        let done = gc(root, &reachable, SHIPPED_BASE, &format!("tok-gc-{step}")).unwrap();
        let after: BTreeSet<String> = pack_names(root).unwrap().into_iter().collect();
        for (pack, sha) in &before {
            if done.rolled.contains(pack) {
                continue;
            }
            assert!(
                after.contains(pack),
                "step {step}: unrolled pack {pack} was removed"
            );
            assert_eq!(
                &digest(&pack_file(root, pack)),
                sha,
                "step {step}: unrolled pack {pack} changed"
            );
        }
        assert_eq!(done.packs_after, after.len());
        assert!(
            after.len() <= 3,
            "step {step}: {} packs after gc",
            after.len()
        );
        for (name, envelope) in &envelopes {
            assert_eq!(
                read_object(root, name).unwrap().as_ref(),
                Some(envelope),
                "object {name}"
            );
        }
    }
    assert!(verify_packs(root).unwrap().is_empty());
}

#[test]
fn a_stale_staged_path_aliasing_a_live_pack_is_never_written_through_by_the_next_pack_write() {
    let store = scratch("stale-staged");
    let root = store.root.as_path();
    let mut reachable: BTreeSet<String> = BTreeSet::new();
    let mut envelopes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for step in 1..=3 {
        transition(root, step, &mut reachable, &mut envelopes);
        repack(root, &reachable, "gc").expect("the repack succeeds");
    }
    let staged = root.join("tmp").join("gc.naplpack");
    for (offset, victim) in pack_names(root).unwrap().into_iter().enumerate() {
        std::fs::create_dir_all(root.join("tmp")).unwrap();
        let _ = std::fs::remove_file(&staged);
        std::fs::hard_link(pack_file(root, &victim), &staged)
            .expect("the crash state is plantable: the staged path shares the live pack's inode");
        let before: BTreeMap<String, String> = pack_names(root)
            .unwrap()
            .into_iter()
            .map(|pack| {
                let sha = digest(&pack_file(root, &pack));
                (pack, sha)
            })
            .collect();
        transition(root, 4 + offset, &mut reachable, &mut envelopes);
        repack(root, &reachable, "gc").expect("the repack succeeds over the stale link");
        for (pack, sha) in &before {
            assert_eq!(
                &digest(&pack_file(root, pack)),
                sha,
                "pack {pack} was rewritten through the stale staged path"
            );
            assert_eq!(pack, sha, "pack {pack} still hashes to its own name");
        }
        assert!(verify_packs(root).unwrap().is_empty());
    }
    for (name, envelope) in &envelopes {
        assert_eq!(
            read_object(root, name).unwrap().as_ref(),
            Some(envelope),
            "object {name}"
        );
    }
}
