use super::fsx::Tree;
use super::session::Session;
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Written {
    pub objects: usize,
    pub bytes: u64,
    pub lines: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub objects: usize,
    pub bytes: u64,
    pub lines: usize,
    pub payload_beyond_head: u64,
    pub populate: Written,
}

#[cfg(feature = "proto-linemap-bench")]
pub use enabled::{columns, Ledger, HEADER_TAIL};

#[cfg(not(feature = "proto-linemap-bench"))]
pub use disabled::{columns, Ledger, HEADER_TAIL};

#[cfg(feature = "proto-linemap-bench")]
pub fn metrics(metrics: &mut Map<String, Value>, session: &Session) {
    enabled::metrics(metrics, session);
}

#[cfg(not(feature = "proto-linemap-bench"))]
pub fn metrics(_metrics: &mut Map<String, Value>, _session: &Session) {}

#[cfg(not(feature = "proto-linemap-bench"))]
mod disabled {
    use super::{Totals, Tree, Written};
    use std::path::Path;

    pub const HEADER_TAIL: &str = "";

    pub fn columns(_written: &Written) -> String {
        String::new()
    }

    pub struct Ledger;

    #[derive(Default)]
    pub struct Restored {
        pub present: usize,
    }

    impl Ledger {
        pub fn new(_store: &Path) -> Ledger {
            Ledger
        }

        pub fn record(&mut self, _files: &Tree) -> Result<Written, String> {
            Ok(Written::default())
        }

        pub fn materialize(&self) -> Result<Restored, String> {
            Ok(Restored::default())
        }

        pub fn withdraw(&self, _restored: Restored) -> Result<(), String> {
            Ok(())
        }

        pub fn totals(&self, _populate: Written) -> Totals {
            Totals::default()
        }

        pub fn on_disk(&self) -> Result<usize, String> {
            Ok(0)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_default_build_records_nothing_restores_nothing_and_adds_no_columns() {
            let mut ledger = Ledger::new(Path::new("."));
            let mut files = Tree::new();
            files.insert(
                "ws/m000/src/m000.rs".to_string(),
                b"fn main() {}\n".to_vec(),
            );
            assert_eq!(ledger.record(&files).unwrap(), Written::default());
            assert_eq!(ledger.materialize().unwrap().present, 0);
            assert_eq!(ledger.on_disk().unwrap(), 0);
            assert_eq!(ledger.totals(Written::default()), Totals::default());
            assert_eq!(HEADER_TAIL, "");
            assert_eq!(columns(&Written::default()), "");
        }
    }
}

#[cfg(feature = "proto-linemap-bench")]
mod enabled {
    use super::{Map, Session, Totals, Tree, Value, Written};
    use crate::store::stats::percentile;
    use napl_store::store_linemap::fingerprint::{LineMap, Syntax};
    use napl_store::store_io;
    use napl_store::store_linemap::object;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File};
    use std::io::Read;
    use std::path::{Path, PathBuf};

    const PAYLOAD_HEAD: u64 = 33;
    const ENVELOPE_PREFIX: &[u8] = b"napl-store line-map v1 ";

    pub const HEADER_TAIL: &str = ",linemap_new_objects,linemap_new_bytes,linemap_new_lines";

    pub fn columns(written: &Written) -> String {
        format!(",{},{},{}", written.objects, written.bytes, written.lines)
    }

    pub struct Ledger {
        store: PathBuf,
        held: BTreeMap<String, Vec<u8>>,
        lines: usize,
        bytes: u64,
        payload_beyond_head: u64,
    }

    #[derive(Default)]
    pub struct Restored {
        pub present: usize,
        created: Vec<PathBuf>,
    }

    fn object_path(store: &Path, name: &str) -> PathBuf {
        store.join("objects").join(&name[..2]).join(&name[2..])
    }

    fn head_len(framed: &[u8]) -> Result<usize, String> {
        framed
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|newline| newline + 1)
            .ok_or_else(|| "a line-map envelope has no header line".to_string())
    }

    fn loose_is_line_map(store: &Path, name: &str) -> Result<bool, String> {
        let path = object_path(store, name);
        let mut head = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(ENVELOPE_PREFIX.len() as u64).read_to_end(&mut head))
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        Ok(head.starts_with(ENVELOPE_PREFIX))
    }

    fn packed_line_maps(store: &Path) -> Result<BTreeSet<String>, String> {
        let mut found = BTreeSet::new();
        for pack in store_io::pack_names(store).map_err(|error| error.to_string())? {
            let index = store_io::load_pack_index(store, &pack).map_err(|error| error.to_string())?;
            let path = store
                .join("objects")
                .join("pack")
                .join(format!("pack-{pack}.naplpack"));
            let bytes = fs::read(&path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            for (name, slice) in index {
                let start = usize::try_from(slice.offset).unwrap_or(usize::MAX);
                let member = bytes.get(start..).unwrap_or_default();
                if member.starts_with(ENVELOPE_PREFIX) {
                    found.insert(name);
                }
            }
        }
        Ok(found)
    }

    fn covered(files: &Tree) -> impl Iterator<Item = (&String, &Vec<u8>)> {
        files
            .iter()
            .filter(|(path, _)| path.starts_with("ws/") && path.ends_with(".rs"))
    }

    fn write_new(path: &Path, framed: &[u8]) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
        }
        let staged = path.with_extension("tmp");
        fs::write(&staged, framed)
            .and_then(|()| fs::rename(&staged, path))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }

    impl Ledger {
        pub fn new(store: &Path) -> Ledger {
            Ledger {
                store: store.to_path_buf(),
                held: BTreeMap::new(),
                lines: 0,
                bytes: 0,
                payload_beyond_head: 0,
            }
        }

        pub fn record(&mut self, files: &Tree) -> Result<Written, String> {
            let mut fresh = Written::default();
            for (path, bytes) in covered(files) {
                let syntax = Syntax::of_path(path);
                let stored = object::put(&self.store, bytes, syntax)
                    .map_err(|error| format!("cannot store the line map of {path}: {error}"))?;
                let framed = object::envelope(&object::payload(
                    &LineMap::from_bytes(bytes, syntax),
                    &object::file_hash(bytes),
                ));
                if object::name_of(&framed) != stored.name {
                    return Err(format!(
                        "the line map of {path} was stored under {} but frames to another name",
                        stored.name
                    ));
                }
                if self.held.contains_key(&stored.name) {
                    continue;
                }
                let payload = (framed.len() - head_len(&framed)?) as u64;
                fresh.objects += 1;
                fresh.bytes += framed.len() as u64;
                fresh.lines += stored.lines;
                self.lines += stored.lines;
                self.bytes += framed.len() as u64;
                self.payload_beyond_head += payload.saturating_sub(PAYLOAD_HEAD);
                self.held.insert(stored.name, framed);
            }
            Ok(fresh)
        }

        pub fn materialize(&self) -> Result<Restored, String> {
            let mut restored = Restored {
                present: self.held.len(),
                created: Vec::new(),
            };
            for (name, framed) in &self.held {
                let path = object_path(&self.store, name);
                if !path.exists() {
                    write_new(&path, framed)?;
                    restored.created.push(path);
                }
            }
            Ok(restored)
        }

        pub fn withdraw(&self, restored: Restored) -> Result<(), String> {
            for path in restored.created {
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("cannot withdraw {}: {error}", path.display()))
                    }
                }
            }
            Ok(())
        }

        pub fn on_disk(&self) -> Result<usize, String> {
            let mut found = packed_line_maps(&self.store)?;
            for name in store_io::loose_object_names(&self.store).map_err(|error| error.to_string())? {
                if loose_is_line_map(&self.store, &name)? {
                    found.insert(name);
                }
            }
            Ok(found.len())
        }

        pub fn totals(&self, populate: Written) -> Totals {
            Totals {
                objects: self.held.len(),
                bytes: self.bytes,
                lines: self.lines,
                payload_beyond_head: self.payload_beyond_head,
                populate,
            }
        }
    }

    pub fn metrics(metrics: &mut Map<String, Value>, session: &Session) {
        let totals = &session.linemap;
        let per_step: Vec<f64> = session
            .rows
            .iter()
            .map(|row| row.linemap.bytes as f64)
            .collect();
        let sut_growth: Vec<f64> = session
            .rows
            .iter()
            .map(|row| row.growth_bytes as f64)
            .collect();
        let per_line = if totals.lines == 0 {
            Value::Null
        } else {
            json!(totals.payload_beyond_head as f64 / totals.lines as f64)
        };
        metrics.insert("linemap_objects".to_string(), json!(totals.objects));
        metrics.insert("linemap_bytes_total".to_string(), json!(totals.bytes));
        metrics.insert("linemap_lines_total".to_string(), json!(totals.lines));
        metrics.insert("linemap_payload_bytes_per_line".to_string(), per_line);
        metrics.insert(
            "linemap_populate_bytes".to_string(),
            json!(totals.populate.bytes),
        );
        metrics.insert(
            "linemap_step_bytes_p95".to_string(),
            json!(percentile(&per_step, 95.0).unwrap_or(0.0).round()),
        );
        metrics.insert(
            "in_tree_growth_p95_bytes_sut_only".to_string(),
            json!(percentile(&sut_growth, 95.0).unwrap_or(0.0).round()),
        );
        metrics.insert(
            "fsck_linemap_objects".to_string(),
            json!(session
                .checks
                .last()
                .map_or(0, |check| check.linemap_on_disk)),
        );
        metrics.insert(
            "fsck_runs_with_linemaps".to_string(),
            json!(session
                .checks
                .iter()
                .filter(|check| check.linemap_on_disk > 0)
                .count()),
        );
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::store::fsx::rigs_root;
        use napl_store::store_hash::{verify_object, ObjectKind};

        fn scratch(name: &str) -> PathBuf {
            let dir = rigs_root().join(format!("unit-linemap-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn file_of(lines: usize, salt: &str) -> Vec<u8> {
            (0..lines)
                .map(|line| format!("pub const C_{salt}_{line}: u32 = {line};\n"))
                .collect::<String>()
                .into_bytes()
        }

        fn tree_of(path: &str, bytes: Vec<u8>) -> Tree {
            let mut tree = Tree::new();
            tree.insert(path.to_string(), bytes);
            tree
        }

        #[test]
        fn a_line_map_adds_exactly_four_bytes_per_line_before_framing() {
            let dir = scratch("four");
            let mut ledger = Ledger::new(&dir);
            let mut payloads = Vec::new();
            for lines in [10usize, 11, 25, 400] {
                let written = ledger
                    .record(&tree_of(
                        "ws/m000/src/m000.rs",
                        file_of(lines, &lines.to_string()),
                    ))
                    .unwrap();
                assert_eq!((written.objects, written.lines), (1, lines));
                let header = format!("napl-store line-map v1 {}\n", 33 + 4 * lines);
                assert_eq!(written.bytes as usize, header.len() + 33 + 4 * lines);
                payloads.push((lines, written.bytes as usize - header.len()));
            }
            for pair in payloads.windows(2) {
                let (fewer, wider) = (pair[0], pair[1]);
                assert_eq!(wider.1 - fewer.1, 4 * (wider.0 - fewer.0));
            }
            let totals = ledger.totals(Written::default());
            assert_eq!(totals.payload_beyond_head, 4 * totals.lines as u64);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_stored_line_map_verifies_under_the_line_map_kind_and_decodes_to_its_lines() {
            let dir = scratch("verify");
            let mut ledger = Ledger::new(&dir);
            let bytes = file_of(12, "v");
            ledger
                .record(&tree_of("ws/m001/src/m001.rs", bytes.clone()))
                .unwrap();
            let (name, framed) = ledger.held.iter().next().unwrap();
            let verified = verify_object(name, framed).unwrap();
            assert_eq!(verified.kind, ObjectKind::LineMap);
            let decoded = object::get(&dir, name).unwrap().unwrap();
            assert_eq!(decoded.map.len(), 12);
            assert_eq!(decoded.file_hash, object::file_hash(&bytes));
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn an_unchanged_file_is_deduplicated_and_only_changed_covered_files_get_maps() {
            let dir = scratch("dedupe");
            let mut ledger = Ledger::new(&dir);
            let code = file_of(30, "d");
            let mut tree = tree_of("ws/m000/src/m000.rs", code.clone());
            tree.insert("ws/m000/m000.napl".to_string(), b"# prompt\n".to_vec());
            tree.insert("ws/Cargo.toml".to_string(), b"[workspace]\n".to_vec());
            tree.insert("attr/t000001.yaml".to_string(), b"module: x\n".to_vec());
            let first = ledger.record(&tree).unwrap();
            assert_eq!((first.objects, first.lines), (1, 30));
            let again = ledger
                .record(&tree_of("ws/m000/src/m000.rs", code))
                .unwrap();
            assert_eq!(again, Written::default());
            let moved = ledger
                .record(&tree_of("ws/m000/src/m000.rs", file_of(31, "d")))
                .unwrap();
            assert_eq!(moved.objects, 1);
            assert_eq!(ledger.totals(Written::default()).objects, 2);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn materialize_restores_what_the_sut_swept_and_withdraw_removes_only_those() {
            let dir = scratch("restore");
            let mut ledger = Ledger::new(&dir);
            ledger
                .record(&tree_of("ws/m000/src/m000.rs", file_of(20, "a")))
                .unwrap();
            ledger
                .record(&tree_of("ws/m001/src/m001.rs", file_of(21, "b")))
                .unwrap();
            let names: Vec<String> = ledger.held.keys().cloned().collect();
            fs::remove_file(object_path(&dir, &names[0])).unwrap();
            let restored = ledger.materialize().unwrap();
            assert_eq!((restored.present, restored.created.len()), (2, 1));
            assert!(names.iter().all(|name| object_path(&dir, name).is_file()));
            ledger.withdraw(restored).unwrap();
            assert!(!object_path(&dir, &names[0]).exists());
            assert!(object_path(&dir, &names[1]).is_file());
            let untouched = ledger.materialize().unwrap();
            assert_eq!(untouched.created.len(), 1);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn on_disk_counts_the_line_maps_the_store_holds_loose_or_packed_and_ignores_the_rest() {
            let dir = scratch("ondisk");
            let mut ledger = Ledger::new(&dir);
            assert_eq!(ledger.on_disk().unwrap(), 0);
            ledger
                .record(&tree_of("ws/m000/src/m000.rs", file_of(20, "a")))
                .unwrap();
            ledger
                .record(&tree_of("ws/m001/src/m001.rs", file_of(21, "b")))
                .unwrap();
            assert_eq!(ledger.on_disk().unwrap(), 2);
            let names: Vec<String> = ledger.held.keys().cloned().collect();
            let blob = format!("ab{}", "cd".repeat(31));
            let shard = dir.join("objects").join("ab");
            fs::create_dir_all(&shard).unwrap();
            fs::write(shard.join(&blob[2..]), b"napl-store blob v1 3\nabc").unwrap();
            assert_eq!(ledger.on_disk().unwrap(), 2);
            let mut members = BTreeMap::new();
            members.insert(names[0].clone(), ledger.held[&names[0]].clone());
            let (pack_bytes, index) = store_io::build_pack(&members);
            let pack = store_io::pack_name(&pack_bytes);
            let pack_dir = dir.join("objects").join("pack");
            fs::create_dir_all(&pack_dir).unwrap();
            fs::write(pack_dir.join(format!("pack-{pack}.naplpack")), &pack_bytes).unwrap();
            fs::write(
                pack_dir.join(format!("pack-{pack}.idx")),
                store_io::pack_index_bytes(&index),
            )
            .unwrap();
            assert_eq!(ledger.on_disk().unwrap(), 2);
            fs::remove_file(object_path(&dir, &names[0])).unwrap();
            assert_eq!(ledger.on_disk().unwrap(), 2);
            fs::remove_file(object_path(&dir, &names[1])).unwrap();
            assert_eq!(ledger.on_disk().unwrap(), 1);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn the_series_columns_follow_the_header_tail() {
            let written = Written {
                objects: 2,
                bytes: 3,
                lines: 4,
            };
            assert_eq!(columns(&written), ",2,3,4");
            assert_eq!(HEADER_TAIL.split(',').count() - 1, 3);
        }
    }
}
