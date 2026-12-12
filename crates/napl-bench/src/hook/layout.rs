use crate::hook::platform::set_mode;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const SEGMENTS: &str = "segments";
pub const INDEX: &str = "index.json";
pub const LOCK: &str = "index.lock";
pub const SECRET: &str = "workspace.key";
pub const WORKSPACE_ID: &str = "bench";
pub const BASE_SEGMENT: &str = "01J2KBENCH0000000000000000-1.jsonl";

#[derive(Debug, Clone)]
pub struct Dirs {
    pub root: PathBuf,
    pub workspace: PathBuf,
    pub home: PathBuf,
    pub xdg: PathBuf,
    pub data: PathBuf,
}

impl Dirs {
    pub fn new(root: &Path) -> Dirs {
        let xdg = root.join("xdg");
        Dirs {
            root: root.to_path_buf(),
            workspace: root.join("workspace"),
            home: root.join("home"),
            data: xdg.join("napl").join("workspaces").join(WORKSPACE_ID),
            xdg,
        }
    }

    pub fn env(&self, harness: &str, event: &str) -> Vec<(String, String)> {
        let text = |path: &Path| path.to_string_lossy().into_owned();
        vec![
            ("HOME".to_string(), text(&self.home)),
            ("XDG_DATA_HOME".to_string(), text(&self.xdg)),
            ("NAPL_BENCH_DATA_DIR".to_string(), text(&self.data)),
            (
                "NAPL_BENCH_WORKSPACE_ID".to_string(),
                WORKSPACE_ID.to_string(),
            ),
            ("NAPL_BENCH_HARNESS".to_string(), harness.to_string()),
            ("NAPL_BENCH_EVENT".to_string(), event.to_string()),
        ]
    }

    pub fn segments(&self) -> PathBuf {
        self.data.join(SEGMENTS)
    }
}

pub fn write_baseline(dirs: &Dirs) -> io::Result<()> {
    fs::create_dir_all(dirs.segments())?;
    fs::create_dir_all(&dirs.workspace)?;
    fs::create_dir_all(&dirs.home)?;
    fs::write(dirs.data.join(SECRET), [0x5a_u8; 32])?;
    fs::write(
        dirs.segments().join(BASE_SEGMENT),
        "{\"kind\":\"started\",\"harness\":\"claude-code\"}\n{\"kind\":\"event\",\"harness\":\"claude-code\",\"event\":\"prompt\"}\n",
    )?;
    fs::write(
        dirs.data.join(INDEX),
        format!("{{\"v\":1,\"segments\":[\"{BASE_SEGMENT}\"]}}\n"),
    )
}

pub fn restore_permissions(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let _ = set_mode(path, 0o755);
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                restore_permissions(&entry.path());
            }
        }
    } else {
        let _ = set_mode(path, 0o644);
    }
}

pub fn remove_tree(path: &Path) {
    restore_permissions(path);
    let _ = fs::remove_dir_all(path);
}

pub fn listing(dir: &Path) -> Vec<(String, u64)> {
    let mut found = Vec::new();
    collect(dir, dir, &mut found);
    found.sort();
    found
}

fn collect(base: &Path, dir: &Path, found: &mut Vec<(String, u64)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let relative = path
            .strip_prefix(base)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => collect(base, &path, found),
            Ok(meta) => found.push((relative, meta.len())),
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::test_support::scratch;

    #[test]
    fn the_baseline_has_a_secret_a_segment_and_an_index() {
        let root = scratch("layout-baseline");
        let dirs = Dirs::new(&root);
        write_baseline(&dirs).unwrap();
        assert!(dirs.data.join(SECRET).is_file());
        assert!(dirs.segments().join(BASE_SEGMENT).is_file());
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(dirs.data.join(INDEX)).unwrap()).unwrap();
        assert_eq!(index["v"], 1);
        remove_tree(&root);
        assert!(!root.exists());
    }

    #[test]
    fn xdg_data_home_and_the_data_dir_agree_on_the_c08_path() {
        let dirs = Dirs::new(Path::new("/r"));
        assert_eq!(dirs.data, Path::new("/r/xdg/napl/workspaces/bench"));
        let env = dirs.env("codex", "stop");
        let value = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(value("XDG_DATA_HOME").as_deref(), Some("/r/xdg"));
        assert_eq!(
            value("NAPL_BENCH_DATA_DIR").as_deref(),
            Some("/r/xdg/napl/workspaces/bench")
        );
        assert_eq!(value("NAPL_BENCH_HARNESS").as_deref(), Some("codex"));
    }

    #[test]
    fn remove_tree_removes_a_read_only_tree() {
        let root = scratch("layout-readonly");
        let dirs = Dirs::new(&root);
        write_baseline(&dirs).unwrap();
        set_mode(&dirs.data.join(SECRET), 0o444).unwrap();
        set_mode(&dirs.segments(), 0o555).unwrap();
        set_mode(&dirs.data, 0o555).unwrap();
        remove_tree(&root);
        assert!(!root.exists());
    }

    #[test]
    fn a_listing_changes_when_a_file_is_appended() {
        let root = scratch("layout-listing");
        let dirs = Dirs::new(&root);
        write_baseline(&dirs).unwrap();
        let before = listing(&dirs.data);
        fs::write(dirs.data.join("extra.log"), "x").unwrap();
        assert_ne!(before, listing(&dirs.data));
        remove_tree(&root);
    }
}
