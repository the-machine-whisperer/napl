use std::fs;
use std::path::PathBuf;

pub fn scratch(label: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    let base = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("target profile dir")
        .join("napl-event-store-tests");
    let dir = base.join(format!("{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test scratch");
    dir
}
