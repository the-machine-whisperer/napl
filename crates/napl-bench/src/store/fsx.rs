use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub type Tree = BTreeMap<String, Vec<u8>>;

pub type Stamps = BTreeMap<String, (u64, Option<SystemTime>)>;

const UNTRACKED: [&str; 4] = [
    "staging/",
    "store/tmp/",
    "usage-proxy.state",
    "usage-proxy.jsonl",
];

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub fn tree_digest(tree: &Tree) -> String {
    let mut hasher = Sha256::new();
    for (path, bytes) in tree {
        hasher.update(u64::try_from(path.len()).unwrap_or(0).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update(u64::try_from(bytes.len()).unwrap_or(0).to_le_bytes());
        hasher.update(bytes);
    }
    hex(&hasher.finalize())
}

pub fn chain_digest(previous: &str, next: &str) -> String {
    sha256_hex(format!("{previous}\n{next}").as_bytes())
}

pub fn rigs_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest.ancestors().nth(2).unwrap_or(manifest);
    workspace.join("target").join("rigs").join("store")
}

pub fn write_tree(root: &Path, tree: &Tree) -> io::Result<()> {
    for (path, bytes) in tree {
        let target = root.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, bytes)?;
    }
    Ok(())
}

fn is_tracked(relative: &str) -> bool {
    !UNTRACKED.iter().any(|prefix| relative.starts_with(prefix))
}

fn collect(base: &Path, dir: &Path, into: &mut Stamps) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect(base, &path, into)?;
        } else if kind.is_file() {
            let relative = path
                .strip_prefix(base)
                .map(|stripped| stripped.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if is_tracked(&relative) {
                let meta = entry.metadata()?;
                into.insert(relative, (meta.len(), meta.modified().ok()));
            }
        }
    }
    Ok(())
}

pub fn stamps(napl_dir: &Path) -> io::Result<Stamps> {
    let mut found = Stamps::new();
    collect(napl_dir, napl_dir, &mut found)?;
    Ok(found)
}

pub fn tracked_bytes(stamps: &Stamps) -> u64 {
    stamps.values().map(|(len, _)| *len).sum()
}

pub fn changed_bytes(before: &Stamps, after: &Stamps) -> u64 {
    after
        .iter()
        .filter(|(path, stamp)| before.get(*path) != Some(*stamp))
        .map(|(_, (len, _))| *len)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = rigs_root().join(format!("unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sha256_hex_matches_the_known_digest_of_abc() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_tree_digest_depends_on_every_path_and_byte_and_on_nothing_else() {
        let mut left = Tree::new();
        left.insert("a/x".to_string(), b"one".to_vec());
        left.insert("b".to_string(), b"two".to_vec());
        let mut right = Tree::new();
        right.insert("b".to_string(), b"two".to_vec());
        right.insert("a/x".to_string(), b"one".to_vec());
        assert_eq!(tree_digest(&left), tree_digest(&right));
        right.insert("b".to_string(), b"twp".to_vec());
        assert_ne!(tree_digest(&left), tree_digest(&right));
        let mut moved = Tree::new();
        moved.insert("a/y".to_string(), b"one".to_vec());
        moved.insert("b".to_string(), b"two".to_vec());
        assert_ne!(tree_digest(&left), tree_digest(&moved));
    }

    #[test]
    fn path_and_content_cannot_trade_bytes_to_collide() {
        let mut left = Tree::new();
        left.insert("ab".to_string(), b"c".to_vec());
        let mut right = Tree::new();
        right.insert("a".to_string(), b"bc".to_vec());
        assert_ne!(tree_digest(&left), tree_digest(&right));
    }

    #[test]
    fn the_chain_digest_is_order_sensitive() {
        assert_ne!(chain_digest("a", "b"), chain_digest("b", "a"));
        assert_eq!(chain_digest("a", "b"), chain_digest("a", "b"));
    }

    #[test]
    fn the_rig_root_sits_under_the_workspace_target_directory() {
        let root = rigs_root();
        assert!(root.ends_with("target/rigs/store"));
    }

    #[test]
    fn write_tree_creates_parents_and_stamps_skip_what_git_ignores() {
        let dir = scratch("stamps");
        let mut tree = Tree::new();
        tree.insert("store/HEAD".to_string(), b"head".to_vec());
        tree.insert("attribution/m.yaml".to_string(), b"yaml".to_vec());
        tree.insert("staging/m-1/blob".to_string(), b"litter".to_vec());
        tree.insert("store/tmp/part".to_string(), b"tmp".to_vec());
        tree.insert("usage-proxy.state".to_string(), b"state".to_vec());
        write_tree(&dir, &tree).unwrap();
        let found = stamps(&dir).unwrap();
        let names: Vec<&str> = found.keys().map(String::as_str).collect();
        assert_eq!(names, vec!["attribution/m.yaml", "store/HEAD"]);
        assert_eq!(tracked_bytes(&found), 8);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changed_bytes_counts_new_and_rewritten_files_only() {
        let dir = scratch("changed");
        let mut tree = Tree::new();
        tree.insert("a".to_string(), b"1111".to_vec());
        tree.insert("b".to_string(), b"22".to_vec());
        write_tree(&dir, &tree).unwrap();
        let before = stamps(&dir).unwrap();
        let mut next = Tree::new();
        next.insert("b".to_string(), b"333333".to_vec());
        next.insert("c".to_string(), b"4".to_vec());
        write_tree(&dir, &next).unwrap();
        let after = stamps(&dir).unwrap();
        assert_eq!(changed_bytes(&before, &after), 7);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_directory_has_no_stamps() {
        let missing = rigs_root().join("unit-missing-nothing");
        assert!(stamps(&missing).unwrap().is_empty());
    }
}
