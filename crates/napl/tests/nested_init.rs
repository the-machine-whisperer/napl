mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{data_home, scratch};
use serde_json::Value;

fn init(dir: &Path, args: &[&str]) -> (i32, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_napl"))
        .arg("init")
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("no-home"))
        .env("XDG_DATA_HOME", data_home())
        .output()
        .unwrap();
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

fn resolved(dir: &Path) -> PathBuf {
    if cfg!(windows) {
        dir.to_path_buf()
    } else {
        dir.canonicalize().unwrap()
    }
}

fn repository(dir: &Path) {
    std::fs::create_dir_all(dir.join(".git")).unwrap();
}

fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(here) = open.pop() {
        for entry in std::fs::read_dir(here).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                open.push(path.clone());
                found.insert(path, Vec::new());
            } else {
                found.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
    }
    found
}

#[test]
fn init_in_a_repository_inside_a_workspace_says_whose_workspace_it_takes() {
    let scratch = scratch("nested-init");
    let outer = resolved(&scratch.root).join("ws");
    let inner = outer.join("inner");
    std::fs::create_dir_all(&outer).unwrap();
    assert_eq!(init(&outer, &[]).0, 0);
    repository(&inner);
    let below = inner.join("src");
    std::fs::create_dir_all(&below).unwrap();
    let held = tree(&inner);

    for (from, args) in [(&inner, vec![]), (&below, vec![])] {
        let (code, out) = init(from, &args);
        assert_eq!(code, 0, "{out}");
        let body: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(body["outcome"], "already_initialized");
        let workspace = body["workspaceRoot"].as_str().unwrap();
        let repo = body["repositoryRoot"].as_str().unwrap();
        assert_eq!(Path::new(workspace), outer);
        assert_eq!(Path::new(repo), inner);
        let detail = body["detail"].as_str().unwrap();
        assert!(
            detail.contains(workspace) && detail.contains(repo),
            "{detail}"
        );
        assert!(detail.contains("mkdir .napl"), "{detail}");
        assert_eq!(tree(&inner), held);
    }

    let (code, out) = init(&inner, &["--agent", "codex"]);
    assert_eq!(code, 0, "{out}");
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(Path::new(body["repositoryRoot"].as_str().unwrap()), inner);
    assert!(body["detail"].is_string());
    assert_eq!(tree(&inner), held);

    std::fs::create_dir(inner.join(".napl")).unwrap();
    let (_, out) = init(&inner, &[]);
    let body: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(Path::new(body["workspaceRoot"].as_str().unwrap()), inner);
    assert_eq!(body.get("detail"), None);
}

#[test]
fn an_ordinary_init_prints_what_it_printed_before() {
    let scratch = scratch("ordinary-init");
    let ws = resolved(&scratch.root).join("ws");
    repository(&ws);
    let runs: [&[&str]; 4] = [
        &[],
        &[],
        &["--agent", "codex"],
        &["--agent", "codex", "--remove"],
    ];
    let printed: Vec<String> = runs
        .iter()
        .map(|args| {
            let (code, out) = init(&ws, args);
            assert_eq!(code, 0, "{out}");
            out.replace(&ws.to_string_lossy().replace('\\', "/"), "$ROOT")
        })
        .collect();
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/init-ordinary.txt");
    assert_eq!(
        format!("{}\n", printed.join("\n")),
        std::fs::read_to_string(golden).unwrap()
    );
}
