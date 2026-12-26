use napl_store::store_hash::{verify_object, ObjectKind};
use napl_store::store_io::{publish_object, read_object, sweep_staging};
use std::path::PathBuf;

struct Store {
    root: PathBuf,
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn scratch(label: &str) -> Store {
    let root = std::env::temp_dir().join(format!("napl-staging-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("scratch directory is creatable");
    Store { root }
}

#[test]
fn two_publishers_sharing_an_owner_token_neither_lose_nor_cross_write() {
    let store = scratch("two-owners");
    let root = store.root.as_path();
    std::thread::scope(|scope| {
        for writer in 0..8 {
            scope.spawn(move || {
                for step in 0..40 {
                    let payload = format!("writer {writer} step {step}\n");
                    let name = publish_object(root, ObjectKind::Blob, payload.as_bytes(), "shared")
                        .expect("the publication succeeds");
                    let bytes = read_object(root, &name)
                        .unwrap()
                        .expect("the object exists");
                    verify_object(&name, &bytes).expect("the object holds its own bytes");
                }
            });
        }
    });
    assert_eq!(std::fs::read_dir(root.join("tmp")).unwrap().count(), 0);
}

#[test]
fn a_sweep_removes_dead_writers_files_and_keeps_live_ones() {
    let store = scratch("sweep");
    let tmp = store.root.join("tmp");
    std::fs::create_dir_all(tmp.join("mv-directory")).unwrap();
    for name in [
        "gc.7.0.naplpack",
        "tok.8.1.object",
        "tok.marker",
        "receipt.json",
    ] {
        std::fs::write(tmp.join(name), b"litter").unwrap();
    }
    let swept = sweep_staging(&store.root, &|pid| pid == 8).expect("the sweep succeeds");
    assert_eq!(swept, 2);
    let mut left: Vec<String> = std::fs::read_dir(&tmp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["mv-directory", "receipt.json", "tok.8.1.object"]);
}
