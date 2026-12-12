use napl_store::store_io;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub type Sizes = BTreeMap<String, u64>;

pub fn object_sizes(store_root: &Path) -> Result<Sizes, String> {
    let mut sizes = Sizes::new();
    let packs = store_io::pack_names(store_root).map_err(|error| error.to_string())?;
    for pack in packs {
        let index =
            store_io::load_pack_index(store_root, &pack).map_err(|error| error.to_string())?;
        for (name, slice) in index {
            sizes.insert(name, slice.length);
        }
    }
    let loose = store_io::loose_object_names(store_root).map_err(|error| error.to_string())?;
    for name in loose {
        let path = store_root.join("objects").join(&name[..2]).join(&name[2..]);
        let length = fs::metadata(&path)
            .map(|meta| meta.len())
            .map_err(|error| error.to_string())?;
        sizes.insert(name, length);
    }
    Ok(sizes)
}

pub fn pack_count(store_root: &Path) -> Result<usize, String> {
    store_io::pack_names(store_root)
        .map(|names| names.len())
        .map_err(|error| error.to_string())
}

pub fn new_object_bytes(before: &Sizes, after: &Sizes) -> u64 {
    after
        .iter()
        .filter(|(name, _)| !before.contains_key(*name))
        .map(|(_, length)| *length)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap as Members;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            super::super::fsx::rigs_root().join(format!("unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("objects").join("pack")).unwrap();
        dir
    }

    fn write_pack(root: &Path, members: &Members<String, Vec<u8>>) {
        let (bytes, index) = store_io::build_pack(members);
        let name = store_io::pack_name(&bytes);
        let pack = root.join("objects").join("pack");
        fs::write(pack.join(format!("pack-{name}.naplpack")), &bytes).unwrap();
        fs::write(
            pack.join(format!("pack-{name}.idx")),
            store_io::pack_index_bytes(&index),
        )
        .unwrap();
    }

    #[test]
    fn packed_and_loose_objects_are_both_sized() {
        let root = scratch("sizes");
        let mut members = Members::new();
        members.insert("ab".repeat(32), b"envelope-one".to_vec());
        members.insert("cd".repeat(32), b"two".to_vec());
        write_pack(&root, &members);
        let loose_name = format!("ef{}", "01".repeat(31));
        let shard = root.join("objects").join("ef");
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(&loose_name[2..]), b"loose!").unwrap();
        let sizes = object_sizes(&root).unwrap();
        assert_eq!(sizes.len(), 3);
        assert_eq!(sizes["ab".repeat(32).as_str()], 12);
        assert_eq!(sizes["cd".repeat(32).as_str()], 3);
        assert_eq!(sizes[loose_name.as_str()], 6);
        assert_eq!(pack_count(&root).unwrap(), 1);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn new_object_bytes_sums_only_names_the_earlier_snapshot_lacked() {
        let mut before = Sizes::new();
        before.insert("a".to_string(), 10);
        before.insert("b".to_string(), 20);
        let mut after = before.clone();
        after.insert("c".to_string(), 5);
        after.insert("d".to_string(), 7);
        assert_eq!(new_object_bytes(&before, &after), 12);
        assert_eq!(new_object_bytes(&after, &before), 0);
        assert_eq!(new_object_bytes(&after, &after), 0);
    }

    #[test]
    fn an_empty_store_has_no_objects_and_no_packs() {
        let root = scratch("empty");
        assert!(object_sizes(&root).unwrap().is_empty());
        assert_eq!(pack_count(&root).unwrap(), 0);
        fs::remove_dir_all(&root).unwrap();
    }
}
